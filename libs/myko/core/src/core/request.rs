//! Request context for tracing operations across the Myko system.
//!
//! [`RequestContext`] carries identity and tracing information through command,
//! query, and report execution. It enables:
//!
//! - **Transaction correlation**: All operations in a request share the same `tx`
//! - **Call tracing**: `lineage` tracks the chain of operations (e.g., `["client", "CreateScene", "CreateBinding"]`)
//! - **Client identification**: `client_id` identifies the WebSocket connection that initiated the request
//! - **Server identification**: `host_id` identifies which server is processing the request
//!
//! # Example
//!
//! ```rust,no_run
//! use std::sync::Arc;
//! use uuid::Uuid;
//! use myko::request::RequestContext;
//!
//! // Create initial context from WebSocket request
//! let tx: Arc<str> = "tx-1".into();
//! let client_id: Arc<str> = "client-1".into();
//! let host_id = Uuid::new_v4();
//! let ctx = RequestContext::from_client(tx, client_id, host_id);
//!
//! // Extend lineage for nested operations
//! let child_ctx = ctx.child("CreateBinding");
//! // child_ctx.lineage = ["client", "CreateBinding"]
//! ```

use std::sync::Arc;

use uuid::Uuid;

use crate::entities::client::ClientId;

/// What a cached view or report may learn about the caller that builds it.
///
/// A cached computation is built once and then served to every caller whose
/// cache key matches. The scope fixes both halves together: the caller state
/// installed in the [`RequestContext`] the handler receives, and the caller
/// part of the cache key. Whatever a handler can read about its caller is
/// therefore in its key. Transaction IDs, lineage and timestamps are request
/// metadata and stay those of the caller that built the entry.
///
/// Authorization to subscribe is a separate, per-caller decision made by the
/// transport for every subscription. A scope never grants access.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RequestCacheScope {
    /// One graph for every caller with identical operation parameters.
    ///
    /// The handler receives [`myko_auth::AuthSession::withheld`] and
    /// [`WITHHELD_CLIENT_ID`], so a handler that consults its caller is
    /// denied instead of answering for whoever built the entry.
    #[default]
    Shared,
    /// One graph per principal and effective permission revision.
    ///
    /// The handler receives
    /// [`AuthSession::principal_scope`](myko_auth::AuthSession::principal_scope)
    /// of the caller and [`WITHHELD_CLIENT_ID`]. Use it when the result
    /// depends on who the caller is or on what the caller may do.
    PerPrincipal,
    /// One graph per connection. The handler receives the caller's request unchanged.
    PerClient,
}

/// The client ID of a computation that is not scoped to one connection.
///
/// It matches no connection, so a lookup or comparison against it finds
/// nothing. `None` is not used for this because it means a trusted internal caller.
pub const WITHHELD_CLIENT_ID: &str = "withheld-caller";

/// The caller state one cached computation may observe.
///
/// The cache key and the handler's request are both derived from this value
/// and from nothing else about the caller, which is what keeps a handler from
/// reading caller state its key does not cover.
pub(crate) struct CallerScope {
    auth: Option<myko_auth::AuthSession>,
    client_id: Option<ClientId>,
}

impl CallerScope {
    pub(crate) fn of(request: &RequestContext, scope: RequestCacheScope) -> Self {
        let withheld_client = || Some(ClientId::from(Arc::<str>::from(WITHHELD_CLIENT_ID)));
        match scope {
            RequestCacheScope::Shared => Self {
                auth: Some(myko_auth::AuthSession::withheld()),
                client_id: withheld_client(),
            },
            RequestCacheScope::PerPrincipal => Self {
                auth: request
                    .auth
                    .as_ref()
                    .map(myko_auth::AuthSession::principal_scope),
                client_id: withheld_client(),
            },
            RequestCacheScope::PerClient => Self {
                auth: request.auth.clone(),
                client_id: request.client_id.clone(),
            },
        }
    }

    /// The caller part of a cache key: empty when nothing about the caller
    /// is observable, otherwise an unambiguous rendering of both fields.
    pub(crate) fn cache_partition(&self) -> String {
        let auth = self.auth.as_ref().map(myko_auth::AuthSession::id);
        let client_id = self.client_id.as_deref();
        if auth == Some(myko_auth::AuthSession::withheld().id())
            && client_id == Some(WITHHELD_CLIENT_ID)
        {
            return String::new();
        }
        format!(":client:{client_id:?}:auth:{auth:?}")
    }

    /// The request a handler built under this scope receives.
    pub(crate) fn request(&self, source: Arc<RequestContext>) -> Arc<RequestContext> {
        // Exhaustive on purpose: a new request field must be classified here
        // as caller state or as metadata before this compiles.
        let RequestContext {
            auth: _,
            client_id: _,
            tx,
            lineage,
            host_id,
            created_at,
            windback,
        } = Arc::unwrap_or_clone(source);
        Arc::new(RequestContext {
            auth: self.auth.clone(),
            tx,
            client_id: self.client_id.clone(),
            lineage,
            host_id,
            created_at,
            windback,
        })
    }
}

/// Context that propagates through request processing.
///
/// Created when a request arrives via WebSocket and flows through
/// command execution, query subscriptions, and report generation.
#[derive(Clone, Debug)]
pub struct RequestContext {
    /// External authenticated or anonymous authority. Internal requests have no external session.
    pub auth: Option<myko_auth::AuthSession>,
    /// Transaction ID - same across all operations in one request.
    /// Used to correlate logs, events, and responses.
    pub tx: Arc<str>,

    /// Client ID of the WebSocket connection that initiated this request.
    /// `None` for internal operations (sagas, startup tasks).
    pub client_id: Option<ClientId>,

    /// Call chain tracking the path of execution.
    /// Starts with `["client"]` for WebSocket requests or `["saga", "SagaName"]` for sagas.
    /// Extended via `child()` for nested operations.
    pub lineage: Vec<Arc<str>>,

    /// Server that received the original request.
    pub host_id: Uuid,

    /// ISO timestamp when the request started.
    pub created_at: String,

    /// Windback timestamp for historical state viewing.
    /// When set, queries should return state as of this ISO timestamp.
    /// `None` means the client is viewing live state.
    pub windback: Option<Arc<str>>,
}

impl RequestContext {
    /// Resolve the authenticated application user supplied by the host.
    /// # Errors
    /// Rejects missing, expired or revoked authority and identities without a user.
    pub fn user_id(&self) -> Result<&crate::identity::UserId, myko_auth::AuthError> {
        let session = self
            .auth
            .as_ref()
            .ok_or(myko_auth::AuthError::Unauthenticated)?;
        session.check()?;
        session
            .identity()
            .and_then(|identity| identity.user_id.as_ref())
            .filter(|id| !id.as_ref().is_empty())
            .ok_or(myko_auth::AuthError::Unauthenticated)
    }

    #[must_use]
    pub fn with_auth(mut self, auth: Option<myko_auth::AuthSession>) -> Self {
        self.auth = auth;
        self
    }

    /// Create a new `RequestContext` with explicit values.
    pub fn new(
        tx: Arc<str>,
        client_id: Option<Arc<str>>,
        lineage: Vec<Arc<str>>,
        host_id: Uuid,
        created_at: String,
    ) -> Self {
        Self {
            auth: None,
            tx,
            client_id: client_id.map(Into::into),
            lineage,
            host_id,
            created_at,
            windback: None,
        }
    }

    /// Create a context for a client-initiated request.
    ///
    /// Sets lineage to `["client"]` and `created_at` to current time.
    /// Use `from_client_with_windback` to include windback state.
    #[must_use]
    pub fn from_client(tx: Arc<str>, client_id: Arc<str>, host_id: Uuid) -> Self {
        Self {
            auth: None,
            tx,
            client_id: Some(client_id.into()),
            lineage: vec![Arc::from("client")],
            host_id,
            created_at: chrono::Utc::now().to_rfc3339(),
            windback: None,
        }
    }

    /// Create a context for a client-initiated request with windback state.
    ///
    /// Sets lineage to `["client"]` and `created_at` to current time.
    #[must_use]
    pub fn from_client_with_windback(
        tx: Arc<str>,
        client_id: Arc<str>,
        host_id: Uuid,
        windback: Option<Arc<str>>,
    ) -> Self {
        Self {
            auth: None,
            tx,
            client_id: Some(client_id.into()),
            lineage: vec![Arc::from("client")],
            host_id,
            created_at: chrono::Utc::now().to_rfc3339(),
            windback,
        }
    }

    /// Create a context for an internal operation (no client).
    ///
    /// Used for saga-initiated operations, startup tasks, etc.
    #[must_use]
    pub fn internal(tx: Arc<str>, host_id: Uuid, origin: &str) -> Self {
        Self {
            auth: None,
            tx,
            client_id: None,
            lineage: vec![Arc::from(origin)],
            host_id,
            created_at: chrono::Utc::now().to_rfc3339(),
            windback: None,
        }
    }

    /// Create a child context with extended lineage.
    ///
    /// Used when making sub-operations (nested commands, queries from reports, etc.)
    /// to track the call chain. Preserves the parent's windback state.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use std::sync::Arc;
    /// use uuid::Uuid;
    /// use myko::request::RequestContext;
    ///
    /// let tx: Arc<str> = "tx-1".into();
    /// let client_id: Arc<str> = "client-1".into();
    /// let host_id = Uuid::new_v4();
    /// let parent = RequestContext::from_client(tx, client_id, host_id);
    /// let child = parent.child("CreateBinding");
    /// assert_eq!(child.lineage.len(), 2);
    /// assert_eq!(child.lineage[0].as_ref(), "client");
    /// assert_eq!(child.lineage[1].as_ref(), "CreateBinding");
    /// ```
    #[must_use]
    pub fn child(&self, operation: &str) -> Self {
        let mut lineage = self.lineage.clone();
        lineage.push(Arc::from(operation));
        Self {
            auth: self.auth.clone(),
            tx: self.tx.clone(),
            client_id: self.client_id.clone(),
            lineage,
            host_id: self.host_id,
            created_at: self.created_at.clone(),
            windback: self.windback.clone(),
        }
    }

    /// Check if this context is in windback mode.
    #[must_use]
    pub const fn is_windback(&self) -> bool {
        self.windback.is_some()
    }

    /// Get the windback timestamp if set.
    #[must_use]
    pub fn windback(&self) -> Option<&str> {
        self.windback.as_deref()
    }

    /// Get the transaction ID as a string slice.
    #[must_use]
    pub fn tx(&self) -> &str {
        &self.tx
    }

    /// Get the client ID if present.
    #[must_use]
    pub fn client_id(&self) -> Option<&str> {
        self.client_id.as_deref()
    }

    /// Dispatch origin — the first lineage element (`"client"` for native-WS
    /// requests and MCP-stdio-over-WS, `"mcp"` for MCP HTTP/WS in-process,
    /// `"saga"` for saga-initiated operations). Used to tag dispatch metrics
    /// by transport/origin.
    #[must_use]
    pub fn origin(&self) -> &str {
        self.lineage
            .first()
            .map_or("unknown", std::convert::AsRef::as_ref)
    }

    /// Get the lineage as a string for logging.
    #[must_use]
    pub fn lineage_string(&self) -> String {
        self.lineage
            .iter()
            .map(std::convert::AsRef::as_ref)
            .collect::<Vec<_>>()
            .join(" → ")
    }
}
