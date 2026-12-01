//! Explicit partition fan-out shared by generated commands and opt-in handlers.

use std::{collections::BTreeMap, sync::Arc};

use serde::Serialize;

use super::{CommandContext, CommandError};
use crate::{
    item::Eventable, prelude::WithId, server::PartitionKey, wire::command::PartitionCommandOutcome,
};

impl CommandContext {
    fn routing_error(&self, message: impl std::fmt::Display) -> CommandError {
        CommandError::new(
            self.req.tx.to_string(),
            self.command_id.to_string(),
            message.to_string(),
        )
    }

    /// Run an ID-addressed operation once per owning partition, ignoring missing IDs.
    /// Explicit partition contexts stay scoped; shared types execute once as before.
    /// All routing is resolved before execution, in partition-key order. Results retain
    /// that order. This is opt-in for custom handlers, never inferred from field names.
    ///
    /// # Errors
    /// Ambiguous IDs or unavailable contexts fail before execution. Execution continues
    /// after a partition fails; the error carries every partition's outcome. Neither
    /// successful nor failed partitions are rolled back. Retrying the whole command
    /// may repeat successful work.
    pub fn execute_partitioned_ids<R: Serialize>(
        &self,
        entity_type: &str,
        ids: &[Arc<str>],
        mut execute: impl FnMut(&Self, &[Arc<str>]) -> Result<R, CommandError>,
    ) -> Result<Vec<R>, CommandError> {
        if self.partition_key().is_some() || !self.server_ctx().is_partitioned(entity_type) {
            return execute(self, ids).map(|result| vec![result]);
        }
        let mut groups = BTreeMap::<PartitionKey, (Self, Vec<Arc<str>>)>::new();
        let mut owners = BTreeMap::new();
        let mut keys = self.server_ctx().partition_keys();
        keys.sort();
        for key in keys {
            let candidate = self.in_partition(&key)?;
            let Some(store) = candidate.server_ctx().registry.get(entity_type) else {
                continue;
            };
            for id in ids {
                if store.get_value(id).is_none() {
                    continue;
                }
                if let Some(previous) = owners.insert(id.clone(), key.clone())
                    && previous != key
                {
                    return Err(self.routing_error(format!(
                        "ambiguous {entity_type} ID {id}: found in partitions {previous} and {key}"
                    )));
                }
                groups
                    .entry(key.clone())
                    .or_insert_with(|| (candidate.clone(), Vec::new()))
                    .1
                    .push(id.clone());
            }
        }
        self.execute_partition_groups(groups.into_values().collect(), Clone::clone, execute)
    }

    /// Run an item-addressed operation once per destination partition. New rows use
    /// the schema's item route; every destination must resolve and be open before
    /// any operation executes. Custom handlers can opt into the same machinery.
    ///
    /// # Errors
    /// Returns routing errors before writes, or an error containing all partition
    /// outcomes after execution failures. There is no cross-partition rollback.
    pub fn execute_partitioned_items<T: Eventable + Clone, R: Serialize>(
        &self,
        items: &[T],
        mut execute: impl FnMut(&Self, &[T]) -> Result<R, CommandError>,
    ) -> Result<Vec<R>, CommandError> {
        if self.partition_key().is_some()
            || !self.server_ctx().is_partitioned(T::ENTITY_NAME_STATIC)
        {
            return execute(self, items).map(|result| vec![result]);
        }
        let mut groups = BTreeMap::<PartitionKey, (Self, Vec<T>)>::new();
        let partitions = self
            .server_ctx()
            .partitions()
            .ok_or_else(|| self.routing_error("partition schema unavailable"))?;
        for item in items {
            let key = partitions.home_of(item).ok_or_else(|| {
                self.routing_error(format!(
                    "no partition for {} {}",
                    T::ENTITY_NAME_STATIC,
                    item.id()
                ))
            })?;
            let candidate = self.in_partition(&key)?;
            groups
                .entry(key)
                .or_insert_with(|| (candidate, Vec::new()))
                .1
                .push(item.clone());
        }
        self.execute_partition_groups(groups.into_values().collect(), WithId::id, execute)
    }

    /// Resolve one existing record for a generated single-record command.
    ///
    /// # Errors
    /// Fails if the ID is absent or ambiguous across open partitions.
    #[doc(hidden)]
    pub fn context_for_id(&self, entity_type: &str, id: &Arc<str>) -> Result<Self, CommandError> {
        let contexts =
            self.execute_partitioned_ids(entity_type, std::slice::from_ref(id), |ctx, _| {
                Ok(ctx.partition_key().map(ToString::to_string))
            })?;
        match contexts.first() {
            Some(Some(key)) => self.in_partition(&PartitionKey::new(key.clone())),
            Some(None) => Ok(self.clone()),
            None => Err(self.routing_error(format!("{entity_type} not found: {id}"))),
        }
    }

    fn server_ctx(&self) -> &Arc<crate::server::MykoServerContext> {
        crate::core::capability::ServerScoped::__server_ctx(self)
    }

    fn execute_partition_groups<T, R: Serialize>(
        &self,
        groups: Vec<(Self, Vec<T>)>,
        id: impl Fn(&T) -> Arc<str>,
        mut execute: impl FnMut(&Self, &[T]) -> Result<R, CommandError>,
    ) -> Result<Vec<R>, CommandError> {
        let mut results = Vec::new();
        let mut outcomes = Vec::new();
        let mut failed = false;
        for (ctx, inputs) in groups {
            let result = execute(&ctx, &inputs).and_then(|value| {
                serde_json::to_value(&value)
                    .map(|json| (value, json))
                    .map_err(|e| self.routing_error(e))
            });
            let (output, error) = match result {
                Ok((value, json)) => {
                    results.push(value);
                    (Some(json), None)
                }
                Err(error) => {
                    failed = true;
                    (None, Some(error.message))
                }
            };
            outcomes.push(PartitionCommandOutcome {
                partition: ctx.partition_key().map(ToString::to_string),
                ids: inputs.iter().map(|input| id(input).to_string()).collect(),
                result: output,
                error,
            });
        }
        if !failed {
            return Ok(results);
        }
        // String-only clients (including MCP) must not lose partial-success information.
        let summary = serde_json::to_string(&outcomes).map_err(|e| self.routing_error(e))?;
        let mut error = self.routing_error(format!(
            "partitioned command failed; completed writes are not rolled back; outcomes: {summary}"
        ));
        error.partition_outcomes = outcomes;
        Err(error)
    }
}
