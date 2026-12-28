//! Storage a server starts from in place of a shared log.

use std::{any::Any, sync::Arc};

use uuid::Uuid;

use super::{HistoryReplayProvider, LogLoad, Persister};

/// Durable storage one server owns: where its writes go, the rows it held
/// when it last stopped, and the id it keeps across starts.
///
/// No other process writes it, so nothing is tailed. The server reads it
/// once, before it reports ready.
pub trait DurableStore: Send + Sync + 'static {
    /// The persister every durable write leaves through.
    fn persister(&self) -> Arc<dyn Persister>;

    /// The host id of the server on this store, the same on every start.
    fn host_id(&self) -> Uuid;

    /// Hands `load` the newest state of every row the store holds, and names
    /// each row it keeps back with [`LogLoad::leave`]. A row it does neither
    /// with counts as absent, and what belongs to it is removed.
    ///
    /// # Errors
    ///
    /// Returns an error when the rows cannot be read, or were handed over
    /// before.
    fn load(&self, load: &mut LogLoad) -> Result<(), String>;

    /// Makes every write the persister accepted durable, and takes no more.
    /// The server calls it once it stops serving. The store decides when a
    /// disk that takes nothing in is given up. The default does nothing, for a store whose writes are durable
    /// when `persist` returns.
    ///
    /// # Errors
    ///
    /// Returns how many accepted writes are not durable, and why.
    fn close(&self) -> Result<(), String> {
        Ok(())
    }

    /// The history of what the persister wrote, for undo, history and
    /// replay. The server uses it unless it was given another. `None`, the
    /// default, for a store that keeps none.
    fn history(&self) -> Option<Arc<dyn HistoryReplayProvider>> {
        None
    }

    /// The store itself, for what joins it to a network. `None`, the default,
    /// for a store that nothing can join.
    fn as_any(&self) -> Option<&dyn Any> {
        None
    }
}
