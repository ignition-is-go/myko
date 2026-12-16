//! Saga context for accessing server resources during event processing.
//!
//! Sagas react to events and emit **commands** — never events. The emitted
//! `SagaCommand`s are executed by the server against a `CommandContext`, which
//! is where any state mutation happens. So the [`SagaContext`] a saga receives
//! is a minimal *read* context: server identity and the store registry, enough
//! to decide which commands to emit.
//!
//! # Example
//!
//! ```rust,no_run
//! use myko::event::MEvent;
//! use myko::saga::SagaContext;
//!
//! fn is_ours(event: &MEvent, ctx: &SagaContext) -> bool {
//!     // Only react to events this server originated.
//!     event.source_id.as_deref() == Some(&ctx.host_id().to_string())
//! }
//! ```

use std::sync::Arc;

use uuid::Uuid;

use crate::store::StoreRegistry;

/// Context provided to sagas during event processing.
///
/// A saga's job is to react to events and emit commands (executed later against
/// a `CommandContext`), so this is a read-only context — server identity plus
/// the store registry to decide which commands to emit. It deliberately carries
/// no way to emit events or mutate state directly.
///
/// # Delivery is at-least-once
///
/// A saga can be handed the same change more than once, so its commands must
/// tolerate repeats. Nothing deduplicates across these cases:
///
/// - Events other hosts write to a shared log reach every process that reads
///   it, so two processes of one service each run their sagas for one write.
///   [`host_id`](Self::host_id) differs per process and cannot elect one.
/// - A producer that retries a failed batch can insert a row twice when the
///   first attempt committed but its acknowledgement was lost.
/// - A server that keeps a saga cursor hands its sagas, at startup, every row
///   committed after the last saved cursor, including rows they had handled
///   before the process stopped.
///
/// Make the command idempotent: key the rows it writes on the triggering item
/// rather than appending, or check the store before acting.
#[derive(Clone)]
pub struct SagaContext {
    /// Server host ID
    pub(crate) host_id: Uuid,

    /// Store registry for accessing entities
    pub(crate) registry: Arc<StoreRegistry>,

    /// The server, when it may be partitioned: an event's rows live in the
    /// registry of the partition that holds them.
    server: Option<crate::server::MykoServerContext>,
}

impl SagaContext {
    /// Retain causal attribution while handling one delivered event. Keep the
    /// returned token with an emitted command until it executes or is discarded.
    #[must_use]
    pub fn begin_event(&self, event: &crate::wire::MEvent) -> crate::store::CommandCausation {
        self.registry.transactions.receive(&event.tx)
    }

    /// Create a new `SagaContext`
    #[must_use]
    pub const fn new(host_id: Uuid, registry: Arc<StoreRegistry>) -> Self {
        Self {
            host_id,
            registry,
            server: None,
        }
    }

    /// This context on `server`, so [`for_event`](Self::for_event) reads a
    /// partitioned event's rows where they live.
    #[must_use]
    pub fn with_server(mut self, server: crate::server::MykoServerContext) -> Self {
        self.registry = Arc::clone(&server.registry);
        self.server = Some(server);
        self
    }

    /// The context whose registry holds `event`'s row: its partition's for a
    /// partitioned type, this one otherwise.
    ///
    /// # Errors
    /// When the event's partition is not open, so no registry holds the row.
    pub fn for_event(
        &self,
        event: &crate::wire::MEvent,
    ) -> Result<Self, crate::server::PartitionError> {
        let Some(server) = &self.server else {
            return Ok(self.clone());
        };
        let held = server.event_context(event)?;
        Ok(Self {
            host_id: self.host_id,
            registry: Arc::clone(&held.registry),
            server: Some(held),
        })
    }

    /// Get the host ID for this server.
    ///
    /// Inherent (not [`RequestScoped`](crate::core::capability::RequestScoped)):
    /// a saga has no originating [`RequestContext`], so `host_id` stays here.
    #[must_use]
    pub const fn host_id(&self) -> Uuid {
        self.host_id
    }
}

impl crate::core::capability::sealed::Sealed for SagaContext {}
impl crate::core::capability::RegistryScoped for SagaContext {
    fn __registry(&self) -> &Arc<StoreRegistry> {
        &self.registry
    }
}
