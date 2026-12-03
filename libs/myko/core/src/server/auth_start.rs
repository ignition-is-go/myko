//! Authentication that starts with a Myko server.

use std::sync::Arc;

use super::MykoServerContext;

/// Authentication that a server applies to its transports and starts with it.
///
/// `MykoServerBuilder::with_auth` in `myko-server` takes the provider when the server is
/// built and calls [`start`](Self::start) once the server has replayed its
/// stored events, before the application's `after_init` hook and before the
/// listener opens. An implementation installs whatever state its provider
/// needs there, so applications never call a separate install step.
pub trait MykoServerAuth: Send + 'static {
    /// The provider applied to every external transport, or `None` to serve
    /// without authentication.
    fn provider(&self) -> Option<Arc<myko_auth::MykoAuthProvider>>;

    /// Install state on the replayed server. The returned guard is kept until
    /// the server is dropped. An error stops startup before the listener opens.
    ///
    /// # Errors
    /// Returns any failure that leaves authentication unusable.
    fn start(
        self: Box<Self>,
        context: MykoServerContext,
    ) -> Result<Box<dyn std::any::Any + Send + Sync>, Box<dyn std::error::Error + Send + Sync>>;
}
