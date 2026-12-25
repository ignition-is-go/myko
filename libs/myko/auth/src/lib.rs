//! Authentication and authorization contracts for Myko servers and clients.
//!
//! A Myko server asks two questions of every connection and request. The
//! [`Authenticator`] answers "who is this?" once per WebSocket connection or
//! HTTP request, from the bearer token or session the transport carried. The
//! [`Authorizer`] answers "may they do this?" for every query, report,
//! command and client event, from the app's current policy. A
//! [`MykoAuthProvider`] pairs the two and is handed to `myko-server`.
//!
//! Depend on this crate to write or compose those policies. It also defines
//! [`CredentialProvider`], which a native or browser Myko client uses to
//! attach a token to each connection, and the protected-resource metadata an
//! MCP endpoint advertises ([`OAuthResource`]). It builds for
//! `wasm32-unknown-unknown`.
//!
//! The protocol work lives in two native-only crates:
//!
//! - `myko-auth-client` obtains tokens from an external OAuth 2.0
//!   authorization server: a service with client credentials, or a person
//!   through the device flow or the system browser.
//! - `myko-auth-jwt` verifies those tokens on the server and implements
//!   [`Authenticator`] for them.
//!
//! Myko never reads environment variables and is not an authorization
//! server: the app passes its configuration in, and an external provider
//! issues every token.
//!
//! # Example
//!
//! A server that admits only the Asset Store's service client, refuses
//! commands from everyone else, and tells MCP clients where to sign in:
//!
//! ```
//! use std::sync::Arc;
//!
//! use futures::future::BoxFuture;
//! use myko_auth::{
//!     AuthError, AuthenticatedIdentity, Authenticator, AuthorizationRequest, Authorizer,
//!     Credentials, MykoAuthProvider, OAuthResource, OperationKind, ServiceClients,
//! };
//!
//! // Stands in for `myko_auth_jwt::JwtAuthenticator` or an app's session check.
//! struct Sessions;
//! impl Authenticator for Sessions {
//!     fn authenticate(
//!         &self,
//!         _credentials: Credentials,
//!     ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>> {
//!         Box::pin(async { Err(AuthError::Unauthenticated) })
//!     }
//! }
//!
//! struct ReadOnly;
//! impl Authorizer for ReadOnly {
//!     fn authorize(
//!         &self,
//!         _identity: &AuthenticatedIdentity,
//!         request: AuthorizationRequest<'_>,
//!     ) -> Result<(), AuthError> {
//!         match request {
//!             AuthorizationRequest::Execute { kind: OperationKind::Command, .. } => {
//!                 Err(AuthError::Forbidden)
//!             }
//!             _ => Ok(()),
//!         }
//!     }
//! }
//!
//! let api = OAuthResource::new(
//!     "https://api.example.com",
//!     vec!["https://login.example.com/".into()],
//! )?
//! .with_required_scopes(vec!["openid".into(), "email".into()])?;
//! let provider = MykoAuthProvider::new(
//!     Arc::new(Sessions),
//!     Arc::new(ServiceClients::allow(["asset-store"]).guard(ReadOnly)),
//! )
//! .with_oauth(api)
//! .resolve_mcp_path("/myko/mcp")?;
//! assert_eq!(
//!     provider.mcp_oauth().map(OAuthResource::resource),
//!     Some("https://api.example.com/myko/mcp")
//! );
//! # Ok::<(), AuthError>(())
//! ```
mod access;
pub use access::{
    Access, AccessPolicy, AncestryPath, AuthenticatedAccess, Capability, Content,
    ProtectionRegistration, ResourceRef, RoleKey, RowDenied, RowSide, SubjectRef, Who, fingerprint,
    is_protected,
};
pub mod client_events;
pub mod identity;
pub mod oauth;
pub mod public_access;
pub mod scopes;
mod service_clients;
mod timeouts;
use std::{
    collections::BTreeMap,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::SystemTime,
};

use futures::future::BoxFuture;
pub use oauth::OAuthResource;
pub use scopes::{
    EntityAction, EntityScope, EntityScopeRegistration, OperationScopeRegistration,
    PermissionCatalog, ScopeDecision, ScopeInheritanceRegistration, ScopePolicy, ScopedAuthorizer,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub use service_clients::ServiceClients;
pub use timeouts::Timeouts;

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum PrincipalKind {
    User,
    Service,
    Agent,
}

/// Stable identity is the issuer and subject together, never the socket ID.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct Principal {
    pub issuer: String,
    pub subject: String,
    pub kind: PrincipalKind,
}

/// Claims are verified by the authenticator. Local policy must honor their limits.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuthenticatedIdentity {
    /// Stable application user supplied by the authenticator, distinct from the provider subject.
    #[serde(default)]
    pub user_id: Option<identity::UserId>,
    pub principal: Principal,
    pub client_id: Option<String>,
    pub scopes: Vec<String>,
    pub delegation: Vec<Principal>,
    pub claims: Value,
    pub expires_at: SystemTime,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum OperationKind {
    Query,
    View,
    Report,
    Command,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EventChange {
    Set,
    Delete,
}

#[derive(Clone, Copy, Debug)]
pub enum AuthorizationRequest<'a> {
    Discover {
        kind: OperationKind,
        operation: &'a str,
    },
    Execute {
        kind: OperationKind,
        operation: &'a str,
        arguments: &'a Value,
    },
    CommandResult {
        transaction: &'a str,
    },
    ClientEvent {
        entity_type: &'a str,
        change: EventChange,
        proposed: &'a Value,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthError {
    Unauthenticated,
    Forbidden,
    Expired,
    Revoked,
    Unavailable,
}
impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unauthenticated => "authentication required",
            Self::Forbidden => "permission denied",
            Self::Expired => "credential expired",
            Self::Revoked => "session revoked",
            Self::Unavailable => "authentication unavailable",
        })
    }
}
impl std::error::Error for AuthError {}

/// A transport adapter supplies credentials without storing them in request context.
#[derive(Clone, Default)]
pub struct Credentials {
    pub bearer: Option<String>,
}
impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("bearer", &self.bearer.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

pub trait Authenticator: Send + Sync + 'static {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>>;

    /// Authenticate a request made to the protected resource `audience`. A
    /// bearer token must have been issued for exactly that resource: its `aud`
    /// claim names it. A server configured with
    /// [`MykoAuthProvider::with_oauth`] calls this instead of
    /// [`authenticate`](Self::authenticate).
    ///
    /// The default ignores `audience` and calls `authenticate`, which suits an
    /// authenticator that checks one fixed audience. Override it when one
    /// authenticator serves both the API and the MCP endpoint.
    fn authenticate_for<'a>(
        &'a self,
        credentials: Credentials,
        audience: &'a str,
    ) -> BoxFuture<'a, Result<AuthenticatedIdentity, AuthError>> {
        let _ = audience;
        self.authenticate(credentials)
    }

    /// Authenticate a bearer token whose `aud` claim names any one of
    /// `audiences`. [`MykoAuthProvider::with_accepted_audiences`] calls this so
    /// a server can accept tokens issued for a shared audience, such as the one
    /// a gateway in front of a group of servers signs users in for.
    ///
    /// The default tries [`authenticate_for`](Self::authenticate_for) with each
    /// audience in turn and returns the last error. Override it to verify the
    /// token once against the whole list.
    fn authenticate_for_any<'a>(
        &'a self,
        credentials: Credentials,
        audiences: &'a [String],
    ) -> BoxFuture<'a, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async move {
            let mut last = AuthError::Unauthenticated;
            for audience in audiences {
                match self.authenticate_for(credentials.clone(), audience).await {
                    Ok(identity) => return Ok(identity),
                    Err(error) => last = error,
                }
            }
            Err(last)
        })
    }

    /// Recheck local credential authority for an admitted identity.
    ///
    /// Stateless authenticators can rely on the session's expiry checks. Stateful
    /// authenticators use this hook for session-specific logout or revocation.
    /// This runs repeatedly on transport hot paths. It must be fast, idempotent,
    /// and local, with no network I/O.
    ///
    /// # Errors
    /// Returns an error when the identity's credential is no longer valid.
    /// `Revoked` permanently invalidates the session. Other errors deny the
    /// current check; `Unavailable` can recover when local state is available again.
    fn validate_identity(&self, _identity: &AuthenticatedIdentity) -> Result<(), AuthError> {
        Ok(())
    }

    /// Revive the credential authority behind an identity that an earlier
    /// process admitted, so that later [`validate_identity`](Self::validate_identity)
    /// checks on it pass.
    ///
    /// Runs once per stored OAuth grant at startup and may do I/O. The default
    /// defers to `validate_identity`, which suits authenticators whose check
    /// needs no per-process state. An authenticator that keeps sessions in
    /// durable storage overrides this to load the identity's session again.
    ///
    /// # Errors
    /// `Unavailable` leaves the grant stored for the next start. Any other
    /// error means the login ended, and the grant is deleted.
    fn restore_identity<'a>(
        &'a self,
        identity: &'a AuthenticatedIdentity,
    ) -> BoxFuture<'a, Result<(), AuthError>> {
        Box::pin(async move { self.validate_identity(identity) })
    }
}

/// Decisions read current app state locally. Implementations must enforce credential
/// scopes and delegation limits as well as app grants. Discovery never grants execution.
pub trait Authorizer: Send + Sync + 'static {
    /// # Errors
    /// Returns a denial when the current grants or credential limits reject the request.
    fn authorize(
        &self,
        identity: &AuthenticatedIdentity,
        request: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError>;
    /// Authorize a caller without a verified identity. Explicit public metadata
    /// is allowed by default; applications may impose additional restrictions.
    /// # Errors
    /// Returns a denial for operations not exposed to anonymous callers.
    fn authorize_anonymous(&self, request: AuthorizationRequest<'_>) -> Result<(), AuthError> {
        public_access::authorize(request)
    }
    /// Increment whenever local authorization decisions can change.
    /// Live transports use this to recheck active subscription permissions.
    fn revision(&self) -> u64 {
        0
    }
    /// Invalidation revision for this identity, or for an anonymous session.
    ///
    /// Defaults to global invalidation. Authorizers may isolate unrelated policy
    /// edits by returning a revision of this identity's effective access instead.
    /// It must change whenever existing subscriptions could lose authorization.
    /// `revision()` must also change whenever this value may change; sessions
    /// recompute it only after observing a new global policy revision.
    fn session_revision(&self, _identity: Option<&AuthenticatedIdentity>) -> u64 {
        self.revision()
    }
    /// Whether decisions on `ClientEvent` requests read `proposed`.
    ///
    /// A transport may decode client events straight into their typed items
    /// and build the proposed JSON only for authorizers that read it; one
    /// returning `false` receives `Value::Null` as `proposed`.
    fn inspects_proposed_events(&self) -> bool {
        true
    }
    /// Row-level read access for this caller, or `None` when this authorizer
    /// does not restrict rows. `None` is the default and keeps every row
    /// readable once the operation is authorized, so an authorizer that wraps
    /// another must forward this or it lifts the inner policy's row limits.
    fn row_access(&self, _identity: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        None
    }
}

#[derive(Clone)]
pub struct MykoAuthProvider {
    authenticator: Arc<dyn Authenticator>,
    authorizer: Arc<dyn Authorizer>,
    anonymous_access: bool,
    live_permissions: bool,
    mcp_oauth: Option<OAuthResource>,
    api_oauth: Option<OAuthResource>,
    oauth_server: Option<Arc<oauth::OAuthServer>>,
    accepted_audiences: Vec<String>,
    public_documents: BTreeMap<String, Value>,
}

/// Why [`MykoAuthProvider::with_public_document`] refused a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicDocumentError {
    /// The path is not a relative path of plain segments without a query or fragment.
    InvalidPath(String),
    /// Another public document already uses the path.
    Duplicate(String),
}
impl fmt::Display for PublicDocumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(path) => {
                write!(f, "public document path {path:?} is not a relative path")
            }
            Self::Duplicate(path) => write!(f, "public document path {path:?} is already used"),
        }
    }
}
impl std::error::Error for PublicDocumentError {}

impl MykoAuthProvider {
    pub fn new(authenticator: Arc<dyn Authenticator>, authorizer: Arc<dyn Authorizer>) -> Self {
        Self {
            authenticator,
            authorizer,
            anonymous_access: false,
            live_permissions: false,
            mcp_oauth: None,
            api_oauth: None,
            oauth_server: None,
            accepted_audiences: Vec::new(),
            public_documents: BTreeMap::new(),
        }
    }

    /// Serve `body` as JSON to unauthenticated `GET` requests for `path`,
    /// resolved under the server's Myko WebSocket path: `auth/device` is
    /// served at `/myko/auth/device` by default. Keeping every document under
    /// that prefix lets one ingress rule cover the whole server.
    ///
    /// Use it for discovery documents a client reads before it can sign in.
    /// # Errors
    /// Rejects a path that is absolute, empty, has empty, `.` or `..`
    /// segments, carries a query or fragment, or is already registered. The
    /// server refuses to start when a document resolves to its MCP endpoint
    /// or an OAuth endpoint.
    pub fn with_public_document(
        mut self,
        path: impl Into<String>,
        body: Value,
    ) -> Result<Self, PublicDocumentError> {
        let path = path.into();
        if path.contains(['?', '#'])
            || path.chars().any(char::is_whitespace)
            || path
                .split('/')
                .any(|segment| matches!(segment, "" | "." | ".."))
        {
            return Err(PublicDocumentError::InvalidPath(path));
        }
        if self.public_documents.contains_key(&path) {
            return Err(PublicDocumentError::Duplicate(path));
        }
        self.public_documents.insert(path, body);
        Ok(self)
    }

    /// Also accept bearer tokens issued for any of `audiences`, on the API and
    /// the MCP endpoint alike. Use it when this server belongs to a group whose
    /// gateway signs users in for a shared audience: the group's API audience,
    /// and the gateway's MCP endpoint for tokens it forwards. Each token is
    /// still verified here: issuer, signature, expiry, and an `aud` naming this
    /// server's own resource or one of `audiences`.
    /// # Errors
    /// Rejects an empty audience.
    pub fn with_accepted_audiences<I, A>(mut self, audiences: I) -> Result<Self, AuthError>
    where
        I: IntoIterator<Item = A>,
        A: Into<String>,
    {
        for audience in audiences {
            let audience = audience.into();
            if audience.trim().is_empty() {
                return Err(AuthError::Unavailable);
            }
            if !self.accepted_audiences.contains(&audience) {
                self.accepted_audiences.push(audience);
            }
        }
        Ok(self)
    }

    /// Audiences accepted besides this server's own resources.
    #[must_use]
    pub fn accepted_audiences(&self) -> &[String] {
        &self.accepted_audiences
    }

    /// The public document registered at the relative `path`, if any.
    #[must_use]
    pub fn public_document(&self, path: &str) -> Option<&Value> {
        self.public_documents.get(path)
    }

    /// The relative paths of every registered public document.
    pub fn public_document_paths(&self) -> impl Iterator<Item = &str> {
        self.public_documents.keys().map(String::as_str)
    }
    /// Require authenticated MCP admission and advertise its OAuth resource.
    /// Anonymous Myko WebSocket operations retain their configured policy.
    #[deprecated(
        note = "use with_oauth: it serves the API and the MCP endpoint as separate protected resources and \
                checks each token's audience against the endpoint it was presented to"
    )]
    #[must_use]
    pub fn with_mcp_oauth(mut self, resource: OAuthResource) -> Self {
        self.mcp_oauth = Some(resource);
        self.oauth_server = None;
        self
    }

    #[must_use]
    pub const fn mcp_oauth(&self) -> Option<&OAuthResource> {
        self.mcp_oauth.as_ref()
    }

    /// Whether the MCP endpoint requires a bearer token.
    #[must_use]
    pub const fn protects_mcp(&self) -> bool {
        self.mcp_oauth.is_some() || self.api_oauth.is_some()
    }

    /// The preferred way to accept OAuth bearer tokens. `api` describes the
    /// server's public URL, with no trailing slash, such as
    /// `https://myko.example.com` or `http://localhost:5155`. Its scopes and
    /// `401` hint apply to both resources.
    ///
    /// The server derives the MCP endpoint's resource, `<public URL><MCP path>`,
    /// and serves each resource's RFC 9728 metadata at its own well-known path.
    /// Every bearer token is checked with
    /// [`Authenticator::authenticate_for`] against the resource it was
    /// presented to: the MCP endpoint's for MCP requests, the API's for the
    /// WebSocket. So MCP clients sign in for the MCP endpoint, and its tokens
    /// open nothing else.
    #[must_use]
    pub fn with_oauth(mut self, api: OAuthResource) -> Self {
        self.mcp_oauth = api.at_path(oauth::DEFAULT_MCP_PATH).ok();
        self.api_oauth = Some(api);
        self.oauth_server = None;
        self
    }

    /// Derive the MCP endpoint's resource from [`with_oauth`](Self::with_oauth)
    /// for the server's MCP `path`. [`with_oauth`](Self::with_oauth) derives it
    /// for [`DEFAULT_MCP_PATH`](oauth::DEFAULT_MCP_PATH); a Myko server built
    /// with another MCP path calls this.
    /// # Errors
    /// Rejects a `path` that does not form a valid resource URL.
    pub fn resolve_mcp_path(mut self, path: &str) -> Result<Self, AuthError> {
        if let Some(api) = &self.api_oauth {
            self.mcp_oauth = Some(api.at_path(path)?);
        }
        Ok(self)
    }

    #[must_use]
    pub const fn api_oauth(&self) -> Option<&OAuthResource> {
        self.api_oauth.as_ref()
    }

    /// The protected-resource metadata served at the well-known `path`, if any.
    #[must_use]
    pub fn oauth_metadata_at(&self, path: &str) -> Option<&OAuthResource> {
        let at = |resource: &&OAuthResource| resource.metadata_path() == path;
        self.mcp_oauth
            .as_ref()
            .filter(at)
            .or_else(|| self.api_oauth.as_ref().filter(at))
            .or_else(|| {
                (self.api_oauth.is_none() && path == oauth::ROOT_METADATA_PATH)
                    .then_some(self.mcp_oauth.as_ref())
                    .flatten()
            })
    }

    /// Enable the framework OAuth handoff to a host-owned login/consent UI.
    #[must_use]
    pub fn with_oauth_server(mut self, server: Arc<oauth::OAuthServer>) -> Self {
        self.mcp_oauth = Some(server.resource().clone());
        self.oauth_server = Some(server);
        self
    }

    #[must_use]
    pub const fn oauth_server(&self) -> Option<&Arc<oauth::OAuthServer>> {
        self.oauth_server.as_ref()
    }

    /// Restore the built-in OAuth authority's clients and grants from `store`,
    /// then write every later change through to it. Call once at startup,
    /// before serving. Does nothing without an OAuth server.
    ///
    /// A grant returns only if [`Authenticator::restore_identity`] accepts the
    /// login that approved it, and it stays bound to that login afterwards.
    /// # Errors
    /// Returns an error when the store cannot be read or one is already attached.
    pub async fn restore_oauth(
        &self,
        store: Arc<dyn oauth::OAuthStore>,
    ) -> Result<oauth::OAuthRestore, oauth::OAuthStoreError> {
        let Some(server) = &self.oauth_server else {
            return Ok(oauth::OAuthRestore::default());
        };
        let records = store.load().await?;
        let mut summary = oauth::OAuthRestore::default();
        let mut authorities = std::collections::HashMap::new();
        let mut dropped = Vec::new();
        for record in &records {
            let oauth::OAuthRecord::Grant {
                family, identity, ..
            } = record
            else {
                continue;
            };
            match self.restore_authority(identity).await {
                Ok(authority) => {
                    authorities.insert(family.clone(), authority);
                }
                Err(AuthError::Unavailable) => {
                    summary.deferred = summary.deferred.saturating_add(1);
                }
                Err(_) => dropped.push(family.clone()),
            }
        }
        summary.restored = authorities.len();
        summary.dropped = dropped.len();
        summary.clients = server.restore(store, records, &authorities, dropped)?;
        Ok(summary)
    }

    async fn restore_authority(
        &self,
        identity: &AuthenticatedIdentity,
    ) -> Result<AuthSession, AuthError> {
        if SystemTime::now() >= identity.expires_at {
            return Err(AuthError::Expired);
        }
        self.authenticator.restore_identity(identity).await?;
        let session = AuthSession::from_identity(
            identity.clone(),
            self.session_authorizer(),
            Some(self.authenticator.clone()),
            self.live_permissions,
        );
        session.check()?;
        Ok(session)
    }

    fn session_authorizer(&self) -> Arc<dyn Authorizer> {
        if self.oauth_server.is_some() {
            Arc::new(OAuthFlowAuthorizer(self.authorizer.clone()))
        } else {
            self.authorizer.clone()
        }
    }

    /// Inspect or complete a browser authorization handoff. Approval always
    /// authenticates the submitted session credential before issuing a code.
    /// # Errors
    /// Rejects invalid login state or authority; no anonymous approval is possible.
    pub async fn oauth_flow(
        &self,
        operation: oauth::OAuthFlowOperation,
    ) -> Result<oauth::OAuthFlowReply, String> {
        use oauth::{OAuthFlowOperation, OAuthFlowReply};
        let server = self
            .oauth_server
            .as_ref()
            .ok_or("OAuth authorization is not configured")?;
        match operation {
            OAuthFlowOperation::Inspect { request } => Ok(OAuthFlowReply {
                info: Some(server.inspect(&request).map_err(|e| e.to_string())?),
                redirect: None,
            }),
            OAuthFlowOperation::Complete {
                request,
                credential,
                approve,
            } => {
                let authority = if approve {
                    let credential = credential
                        .filter(|v| !v.is_empty())
                        .ok_or("Sign in before approving access")?;
                    Some(
                        self.authenticate(Credentials {
                            bearer: Some(credential),
                        })
                        .await
                        .map_err(|e| e.to_string())?,
                    )
                } else {
                    None
                };
                Ok(OAuthFlowReply {
                    info: None,
                    redirect: Some(
                        server
                            .complete(&request, authority)
                            .map_err(|e| e.to_string())?,
                    ),
                })
            }
        }
    }

    /// Keep authenticated transports alive across permission edits.
    /// Transports must reauthorize subscriptions and queued data before delivery.
    /// Credential expiry, logout, and explicit session revocation still apply.
    #[must_use]
    pub const fn with_live_permissions(mut self) -> Self {
        self.live_permissions = true;
        self
    }

    /// Enable app-defined anonymous admission even without public decorators.
    /// The authorizer still decides access to each operation.
    #[must_use]
    pub const fn with_anonymous_access(mut self) -> Self {
        self.anonymous_access = true;
        self
    }

    /// Whether a caller without credentials gets in: anonymous access is
    /// enabled, this process declares public operations or events, or the
    /// provider has its own OAuth server.
    #[must_use]
    pub fn admits_anonymous(&self) -> bool {
        self.anonymous_access || public_access::has_registrations() || self.oauth_server.is_some()
    }

    /// Admit an authenticated caller or an explicitly enabled anonymous caller.
    /// Invalid supplied credentials never fall back to anonymous access.
    /// # Errors
    /// Returns an error if admission or credential verification fails.
    pub async fn admit(&self, credentials: Credentials) -> Result<AuthSession, AuthError> {
        if credentials.bearer.is_none() && self.admits_anonymous() {
            return Ok(AuthSession::anonymous(
                self.session_authorizer(),
                self.live_permissions,
            ));
        }
        self.authenticate(credentials).await
    }

    /// [`authenticate`](Self::authenticate) a request to the MCP endpoint.
    /// With [`with_oauth`](Self::with_oauth), tokens must be issued for the MCP
    /// endpoint's resource.
    /// # Errors
    /// Returns an error when credentials are invalid, expired, or verification is unavailable.
    pub async fn authenticate_mcp(
        &self,
        credentials: Credentials,
    ) -> Result<AuthSession, AuthError> {
        let audience = match (&self.api_oauth, &self.mcp_oauth) {
            (Some(_), None) => return Err(AuthError::Unavailable),
            (Some(_), Some(mcp)) => Some(mcp.resource()),
            (None, _) => None,
        };
        self.authenticate_with(audience, credentials).await
    }

    /// # Errors
    /// Returns an error when credentials are invalid, expired, or verification is unavailable.
    pub async fn authenticate(&self, credentials: Credentials) -> Result<AuthSession, AuthError> {
        let audience = self.api_oauth.as_ref().map(OAuthResource::resource);
        self.authenticate_with(audience, credentials).await
    }

    async fn authenticate_with(
        &self,
        audience: Option<&str>,
        credentials: Credentials,
    ) -> Result<AuthSession, AuthError> {
        if let Some(token) = credentials
            .bearer
            .as_deref()
            .filter(|token| token.starts_with("myko_access_"))
        {
            return self
                .oauth_server
                .as_ref()
                .ok_or(AuthError::Unauthenticated)?
                .authenticate(token);
        }
        let identity = match (audience, self.accepted_audiences.is_empty()) {
            (Some(audience), true) => {
                self.authenticator
                    .authenticate_for(credentials, audience)
                    .await?
            }
            (Some(audience), false) => {
                let audiences: Vec<String> = std::iter::once(audience.to_owned())
                    .chain(self.accepted_audiences.iter().cloned())
                    .collect();
                self.authenticator
                    .authenticate_for_any(credentials, &audiences)
                    .await?
            }
            (None, true) => self.authenticator.authenticate(credentials).await?,
            (None, false) => match self.authenticator.authenticate(credentials.clone()).await {
                Ok(identity) => identity,
                Err(AuthError::Unauthenticated) => {
                    self.authenticator
                        .authenticate_for_any(credentials, &self.accepted_audiences)
                        .await?
                }
                Err(error) => return Err(error),
            },
        };
        let session = AuthSession::from_identity(
            identity,
            self.session_authorizer(),
            Some(self.authenticator.clone()),
            self.live_permissions,
        );
        session.check()?;
        Ok(session)
    }
}

#[derive(Clone)]
pub struct AuthSession(Arc<SessionInner>);
struct SessionInner {
    id: String,
    identity: Option<AuthenticatedIdentity>,
    authorizer: Arc<dyn Authorizer>,
    revision: u64,
    live_permissions: bool,
    observed_policy_revision: AtomicU64,
    revoked: AtomicBool,
    authenticator: Option<Arc<dyn Authenticator>>,
}
impl fmt::Debug for AuthSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthSession")
            .field("id", &self.0.id)
            .field(
                "principal",
                &self.0.identity.as_ref().map(|identity| &identity.principal),
            )
            .finish_non_exhaustive()
    }
}
impl AuthSession {
    pub(crate) fn with_deadline(&self, deadline: SystemTime) -> Result<Self, AuthError> {
        self.check()?;
        let mut identity = self.identity().cloned().ok_or(AuthError::Unauthenticated)?;
        identity.expires_at = identity.expires_at.min(deadline);
        Ok(Self::from_identity(
            identity,
            self.0.authorizer.clone(),
            Some(Arc::new(ParentAuthority(self.clone()))),
            self.0.live_permissions,
        ))
    }
    /// Creates a session from a trusted identity without authenticator liveness checks.
    /// Use `MykoAuthProvider::authenticate` to retain the credential authority.
    pub fn new(identity: AuthenticatedIdentity, authorizer: Arc<dyn Authorizer>) -> Self {
        Self::from_identity(identity, authorizer, None, false)
    }

    fn from_identity(
        identity: AuthenticatedIdentity,
        authorizer: Arc<dyn Authorizer>,
        authenticator: Option<Arc<dyn Authenticator>>,
        live_permissions: bool,
    ) -> Self {
        let policy_revision = authorizer.revision();
        let revision = authorizer.session_revision(Some(&identity));
        Self(Arc::new(SessionInner {
            id: uuid::Uuid::new_v4().to_string(),
            identity: Some(identity),
            authorizer,
            revision,
            live_permissions,
            observed_policy_revision: AtomicU64::new(policy_revision),
            revoked: AtomicBool::new(false),
            authenticator,
        }))
    }
    fn anonymous(authorizer: Arc<dyn Authorizer>, live_permissions: bool) -> Self {
        let policy_revision = authorizer.revision();
        let revision = authorizer.session_revision(None);
        Self(Arc::new(SessionInner {
            id: uuid::Uuid::new_v4().to_string(),
            identity: None,
            authorizer,
            revision,
            live_permissions,
            observed_policy_revision: AtomicU64::new(policy_revision),
            revoked: AtomicBool::new(false),
            authenticator: None,
        }))
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.0.id
    }
    #[must_use]
    /// The verified identity, absent for an explicitly admitted anonymous caller.
    pub fn identity(&self) -> Option<&AuthenticatedIdentity> {
        self.0.identity.as_ref()
    }
    #[must_use]
    pub fn uses_live_permissions(&self) -> bool {
        self.0.live_permissions
    }

    /// Whether this session's authorizer reads the proposed item of a client
    /// event; see [`Authorizer::inspects_proposed_events`].
    #[must_use]
    pub fn inspects_proposed_events(&self) -> bool {
        self.0.authorizer.inspects_proposed_events()
    }

    /// Row-level access as of the current policy revision; `None` when the
    /// authorizer does not restrict rows. Read it again after the revision
    /// moves: a subscription's graph is built from the value read here.
    #[must_use]
    pub fn access(&self) -> Option<Arc<Access>> {
        self.0.authorizer.row_access(self.0.identity.as_ref())
    }

    /// Current local authorization policy version, independent of credential validity.
    #[must_use]
    pub fn policy_revision(&self) -> u64 {
        self.0.authorizer.revision()
    }

    pub fn revoke(&self) {
        self.0.revoked.store(true, Ordering::Release);
    }
    /// # Errors
    /// Returns an error when credentials expire or authority is invalidated.
    pub fn check(&self) -> Result<(), AuthError> {
        if self.0.revoked.load(Ordering::Acquire) {
            return Err(AuthError::Revoked);
        }
        if !self.0.live_permissions {
            self.check_policy_revision()?;
        }
        if let Some(identity) = &self.0.identity {
            if SystemTime::now() >= identity.expires_at {
                return Err(AuthError::Expired);
            }
            if let Some(authenticator) = &self.0.authenticator
                && let Err(error) = authenticator.validate_identity(identity)
            {
                if error == AuthError::Revoked {
                    self.revoke();
                }
                return Err(error);
            }
        }
        Ok(())
    }
    fn check_policy_revision(&self) -> Result<(), AuthError> {
        for _ in 0..3 {
            let policy_revision = self.0.authorizer.revision();
            if policy_revision == self.0.observed_policy_revision.load(Ordering::Acquire) {
                return Ok(());
            }
            let revision = self.0.authorizer.session_revision(self.0.identity.as_ref());
            // NOTE(ts): do not cache an effective revision assembled across
            // multiple policy snapshots while concurrent edits are publishing.
            if self.0.authorizer.revision() != policy_revision {
                continue;
            }
            if revision != self.0.revision {
                self.revoke();
                return Err(AuthError::Revoked);
            }
            self.0
                .observed_policy_revision
                .store(policy_revision, Ordering::Release);
            return Ok(());
        }
        Err(AuthError::Unavailable)
    }
    /// # Errors
    /// Returns an error when the session or local policy rejects the request.
    pub fn authorize(&self, request: AuthorizationRequest<'_>) -> Result<(), AuthError> {
        if let AuthorizationRequest::ClientEvent {
            entity_type,
            change,
            ..
        } = request
        {
            self.check()?;
            client_events::authorize(entity_type, change)?;
        }
        for _ in 0..3 {
            self.check()?;
            let revision = self.policy_revision();
            let decision = self.0.identity.as_ref().map_or_else(
                || self.0.authorizer.authorize_anonymous(request),
                |identity| self.0.authorizer.authorize(identity, request),
            );
            self.check()?;
            if self.0.live_permissions && self.policy_revision() != revision {
                continue;
            }
            return decision;
        }
        Err(AuthError::Unavailable)
    }
}

struct ParentAuthority(AuthSession);
impl Authenticator for ParentAuthority {
    fn authenticate(
        &self,
        _credentials: Credentials,
    ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async { Err(AuthError::Unauthenticated) })
    }
    fn validate_identity(&self, _identity: &AuthenticatedIdentity) -> Result<(), AuthError> {
        self.0.check()
    }
}

struct OAuthFlowAuthorizer(Arc<dyn Authorizer>);
fn is_oauth_flow(request: AuthorizationRequest<'_>) -> bool {
    matches!(
        request,
        AuthorizationRequest::Execute {
            kind: OperationKind::Command,
            operation: "MykoOAuthRequest",
            ..
        } | AuthorizationRequest::Discover {
            kind: OperationKind::Command,
            operation: "MykoOAuthRequest"
        }
    )
}
impl Authorizer for OAuthFlowAuthorizer {
    fn authorize(
        &self,
        identity: &AuthenticatedIdentity,
        request: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        if is_oauth_flow(request) {
            Ok(())
        } else {
            self.0.authorize(identity, request)
        }
    }
    fn authorize_anonymous(&self, request: AuthorizationRequest<'_>) -> Result<(), AuthError> {
        if is_oauth_flow(request) {
            Ok(())
        } else {
            self.0.authorize_anonymous(request)
        }
    }
    fn revision(&self) -> u64 {
        self.0.revision()
    }
    fn session_revision(&self, identity: Option<&AuthenticatedIdentity>) -> u64 {
        self.0.session_revision(identity)
    }
    fn inspects_proposed_events(&self) -> bool {
        self.0.inspects_proposed_events()
    }
    fn row_access(&self, identity: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        self.0.row_access(identity)
    }
}

/// Machine clients obtain a valid token at each connection attempt. Implementations
/// cache tokens until renewal is needed. Never include tokens in addresses or logs.
pub trait CredentialProvider: Send + Sync + 'static {
    fn credentials(&self) -> BoxFuture<'_, Result<Credentials, AuthError>>;
}

#[cfg(test)]
mod tests;
