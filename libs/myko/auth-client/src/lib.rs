//! Native clients that obtain access tokens from an external OAuth 2.0
//! authorization server, for a Myko connection or any other API.
//!
//! Use this crate when a program has to present a token: a service that
//! signs in as itself with client credentials ([`ClientCredentials`]), or an
//! app that signs a person in through the device flow or the system browser
//! ([`UserSignIn`]). Both implement
//! [`CredentialProvider`](myko_auth::CredentialProvider), so a Myko client
//! asks them for a fresh token before each connection.
//!
//! Everything starts from a [`Provider`], which names the authorization
//! server by its issuer. The provider reads the issuer's `OpenID Connect`
//! discovery document once, on first use, and every flow built from it shares
//! that discovery and one HTTP client. [`Provider::for_resource`] instead
//! starts from the server the token is for, and reads that server's RFC 9728
//! protected-resource metadata to learn which API to ask for.
//!
//! - Client credentials follow RFC 6749 section 4.4.
//! - The device flow follows RFC 8628. Browser sign-in uses a loopback
//!   redirect with PKCE (RFC 7636 and RFC 8252).
//! - [`TargetResource`] names the API with RFC 8707 `resource` or with the
//!   `audience` parameter Auth0 uses.
//! - Refresh tokens live in a [`TokenStore`] keyed by a [`StoreKey`]; apps
//!   supply durable stores, and [`MemoryStore`] keeps one for the process.
//!
//! The crate never reads environment variables or opens a browser: the app
//! passes its configuration in and shows the [`SignInPhase`] to the user.
//! It is native-only. Its HTTP client, loopback listener and timers need an
//! OS network stack and a Tokio runtime, so it does not build for
//! `wasm32-unknown-unknown`.
//!
//! # Example
//!
//! A service that reads its client secret from a file and requests a token
//! for one API, and an app that signs a person in with the device flow:
//!
//! ```no_run
//! use std::{path::Path, sync::Arc};
//!
//! use myko_auth::{AuthError, CredentialProvider, Timeouts};
//! use myko_auth_client::{
//!     MemoryStore, Provider, PublicClient, Secret, ServiceAccount, SignInPhase, TargetResource,
//! };
//!
//! async fn service() -> Result<String, AuthError> {
//!     let provider = Provider::new("https://login.example.com/", Timeouts::default())?
//!         .with_target(TargetResource::Audience("https://api.example.com".into()));
//!     let account = ServiceAccount::new(
//!         "asset-store",
//!         Secret::from_file(Path::new("/run/secrets/asset-store"))?,
//!     )?;
//!     let credentials = provider.client_credentials(account).with_scope("files:write");
//!     let bearer = credentials.credentials().await?.bearer;
//!     bearer.ok_or(AuthError::Unauthenticated)
//! }
//!
//! async fn person(provider: &Provider) -> Result<(), AuthError> {
//!     let sign_in = provider.user(
//!         PublicClient::new("desktop-app"),
//!         Arc::new(MemoryStore::default()),
//!     )?;
//!     let mut phases = sign_in.phases();
//!     tokio::spawn(async move {
//!         while phases.changed().await.is_ok() {
//!             if let SignInPhase::Waiting { verification_url, user_code, .. } = &*phases.borrow() {
//!                 println!("Open {verification_url} and enter {user_code:?}");
//!             }
//!         }
//!     });
//!     sign_in.device().await
//! }
//! ```

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use oauth2::{AuthUrl, DeviceAuthorizationUrl, TokenResponse, TokenUrl, basic::BasicTokenType};
use openidconnect::{
    AdditionalProviderMetadata, IssuerUrl, ProviderMetadata,
    core::{
        CoreAuthDisplay, CoreClaimName, CoreClaimType, CoreClientAuthMethod, CoreGrantType,
        CoreJsonWebKey, CoreJweContentEncryptionAlgorithm, CoreJweKeyManagementAlgorithm,
        CoreResponseMode, CoreResponseType, CoreSubjectIdentifierType,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::OnceCell;

use myko_auth::{AuthError, Credentials, Timeouts};

mod credentials;
mod secret;
mod store;
mod user;

pub use credentials::ClientCredentials;
pub use secret::{ConfigError, Secret, ServiceAccount};
pub use store::{MemoryStore, StoreKey, TokenStore};
pub use user::{PublicClient, SignInFailure, SignInPhase, UserSignIn};

/// The largest access token Myko accepts or sends.
pub const MAX_TOKEN_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// How a requested token is bound to the protected API.
///
/// This is the one request convention that differs between providers:
/// RFC 8707 names the API with `resource`, Auth0 with `audience`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TargetResource {
    /// The authorization server's default target.
    #[default]
    Default,
    /// RFC 8707 `resource` indicator.
    Resource(String),
    /// Auth0-style `audience` parameter.
    Audience(String),
}

impl TargetResource {
    /// The API identifier a token for this target carries in its `aud` claim.
    #[must_use]
    pub fn api(&self) -> Option<&str> {
        match self {
            Self::Default => None,
            Self::Resource(api) | Self::Audience(api) => Some(api),
        }
    }

    pub(crate) fn param(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::Default => None,
            Self::Resource(api) => Some(("resource", api)),
            Self::Audience(api) => Some(("audience", api)),
        }
    }
}

/// How a confidential client authenticates to the token endpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClientAuth {
    /// `client_secret_basic`, the RFC 6749 default.
    #[default]
    Basic,
    /// `client_secret_post`.
    Post,
}

/// An external authorization server, identified by its issuer.
///
/// Endpoints come from the issuer's OIDC discovery document,
/// fetched once on first use and shared by every clone and every flow built
/// from this provider. A failed discovery is retried on the next use.
#[derive(Clone)]
pub struct Provider {
    issuer: IssuerUrl,
    target: TargetResource,
    timeouts: Timeouts,
    http: reqwest::Client,
    endpoints: Arc<OnceCell<Endpoints>>,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provider")
            .field("issuer", &self.issuer.as_str())
            .field("target", &self.target)
            .field("timeouts", &self.timeouts)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct ResourceMetadata {
    resource: String,
    #[serde(default)]
    authorization_servers: Vec<String>,
}

pub(crate) struct Endpoints {
    pub(crate) token: TokenUrl,
    pub(crate) authorization: AuthUrl,
    /// RFC 8628 device authorization endpoint, when the provider offers one.
    pub(crate) device_authorization: Option<DeviceAuthorizationUrl>,
    pub(crate) jwks: url::Url,
    pub(crate) userinfo: Option<url::Url>,
}

/// The RFC 8628 discovery field that OIDC core metadata lacks.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct DeviceMetadata {
    device_authorization_endpoint: Option<DeviceAuthorizationUrl>,
}
impl AdditionalProviderMetadata for DeviceMetadata {}

type Metadata = ProviderMetadata<
    DeviceMetadata,
    CoreAuthDisplay,
    CoreClientAuthMethod,
    CoreClaimName,
    CoreClaimType,
    CoreGrantType,
    CoreJweContentEncryptionAlgorithm,
    CoreJweKeyManagementAlgorithm,
    CoreJsonWebKey,
    CoreResponseMode,
    CoreResponseType,
    CoreSubjectIdentifierType,
>;

impl Provider {
    /// The issuer is compared exactly, as OIDC requires: it must be
    /// the `issuer` string the provider's discovery document and tokens carry,
    /// including any trailing slash.
    ///
    /// # Errors
    /// Returns [`AuthError::Unavailable`] for an issuer that is not an HTTPS URL
    /// without credentials, query or fragment. Plain HTTP is accepted only for
    /// loopback development hosts.
    pub fn new(issuer: &str, timeouts: Timeouts) -> Result<Self, AuthError> {
        let url = secure_url(issuer)?;
        if url.query().is_some() {
            return Err(AuthError::Unavailable);
        }
        Ok(Self {
            issuer: IssuerUrl::new(issuer.trim().to_owned()).map_err(|_| AuthError::Unavailable)?,
            target: TargetResource::Default,
            timeouts,
            http: http_client(timeouts.http)?,
            endpoints: Arc::new(OnceCell::new()),
        })
    }

    /// The authorization server `expected_issuer`, requesting tokens for the
    /// API of the server at `server_url`, which is learned from the server's
    /// RFC 9728 protected-resource metadata. A machine client then needs
    /// only the server's URL, the issuer it trusts, and its credentials.
    ///
    /// The metadata is read at `/.well-known/oauth-protected-resource`
    /// followed by `server_url`'s path, then without the path. Its
    /// `authorization_servers` must list `expected_issuer` exactly: the
    /// server is never trusted to choose where a client secret is sent. Its
    /// `resource` must share `server_url`'s origin (`ws` counts as `http`,
    /// `wss` as `https`) and becomes the RFC 8707 `resource` target.
    ///
    /// # Errors
    /// Returns [`AuthError::Unavailable`] for an unusable issuer or server
    /// URL, metadata that cannot be read, or metadata that fails either check.
    pub async fn for_resource(
        server_url: &str,
        expected_issuer: &str,
        timeouts: Timeouts,
    ) -> Result<Self, AuthError> {
        const METADATA: &str = "/.well-known/oauth-protected-resource";
        let provider = Self::new(expected_issuer, timeouts)?;
        secure_transport(server_url)?;
        let mut server = url::Url::parse(server_url.trim()).map_err(|_| AuthError::Unavailable)?;
        let scheme = if matches!(server.scheme(), "ws" | "http") {
            "http"
        } else {
            "https"
        };
        server
            .set_scheme(scheme)
            .map_err(|()| AuthError::Unavailable)?;
        server.set_query(None);
        server.set_fragment(None);
        let path = server.path().trim_end_matches('/').to_owned();
        let mut candidates = vec![format!("{METADATA}{path}")];
        if !path.is_empty() {
            candidates.push(METADATA.to_owned());
        }
        let mut metadata = None;
        for candidate in candidates {
            let mut url = server.clone();
            url.set_path(&candidate);
            let response = provider
                .http
                .get(url)
                .send()
                .await
                .map_err(|_| AuthError::Unavailable)?;
            if response.status() != reqwest::StatusCode::NOT_FOUND {
                metadata = Some(read_json(response).await?);
                break;
            }
        }
        let metadata: ResourceMetadata =
            serde_json::from_value(metadata.ok_or(AuthError::Unavailable)?)
                .map_err(|_| AuthError::Unavailable)?;
        let resource = secure_url(&metadata.resource)?;
        if !metadata
            .authorization_servers
            .iter()
            .any(|issuer| issuer == provider.issuer())
            || resource.origin() != server.origin()
        {
            return Err(AuthError::Unavailable);
        }
        Ok(provider.with_target(TargetResource::Resource(metadata.resource)))
    }

    /// The API every token from this provider is requested for, unless a flow
    /// overrides it.
    #[must_use]
    pub fn with_target(mut self, target: TargetResource) -> Self {
        self.target = target;
        self
    }

    #[must_use]
    pub fn issuer(&self) -> &str {
        self.issuer.as_str()
    }

    #[must_use]
    pub const fn target(&self) -> &TargetResource {
        &self.target
    }

    #[must_use]
    pub const fn timeouts(&self) -> Timeouts {
        self.timeouts
    }

    /// Obtain tokens for a service with the client credentials grant.
    #[must_use]
    pub fn client_credentials(&self, account: ServiceAccount) -> ClientCredentials {
        ClientCredentials::new(self.clone(), account)
    }

    /// Sign a user in through this public (secretless) client, with the
    /// device flow or the system browser, keeping the refresh token in `store`.
    ///
    /// # Errors
    /// Returns [`AuthError::Unavailable`] for a blank client ID.
    pub fn user(
        &self,
        client: PublicClient,
        store: Arc<dyn TokenStore>,
    ) -> Result<UserSignIn, AuthError> {
        UserSignIn::new(self.clone(), client, store)
    }

    /// The HTTP client every request derived from this provider uses: no
    /// redirects, and the provider's per-request timeout.
    #[must_use]
    pub const fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Send discovery and every request derived from this provider through
    /// `http`, for callers that need their own trust roots or proxy policy.
    #[must_use]
    pub fn with_http(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self
    }

    /// The `jwks_uri` of the issuer's discovery document, for verifying the
    /// tokens this provider issues.
    ///
    /// # Errors
    /// Returns [`AuthError::Unavailable`] when discovery fails.
    pub async fn jwks_uri(&self) -> Result<url::Url, AuthError> {
        Ok(self.endpoints().await?.jwks.clone())
    }

    /// The OIDC `userinfo_endpoint` of the issuer's discovery document, when
    /// it advertises one.
    ///
    /// # Errors
    /// Returns [`AuthError::Unavailable`] when discovery fails.
    pub async fn userinfo_uri(&self) -> Result<Option<url::Url>, AuthError> {
        Ok(self.endpoints().await?.userinfo.clone())
    }

    pub(crate) async fn endpoints(&self) -> Result<&Endpoints, AuthError> {
        self.endpoints
            .get_or_try_init(|| async {
                let metadata = Metadata::discover_async(self.issuer.clone(), &self.http)
                    .await
                    .map_err(|_| AuthError::Unavailable)?;
                endpoints(&metadata)
            })
            .await
    }
}

fn endpoints(metadata: &Metadata) -> Result<Endpoints, AuthError> {
    let token = metadata.token_endpoint().ok_or(AuthError::Unavailable)?;
    secure_url(token.as_str())?;
    let authorization = metadata.authorization_endpoint();
    secure_url(authorization.as_str())?;
    let device_authorization = metadata
        .additional_metadata()
        .device_authorization_endpoint
        .clone();
    if let Some(device) = &device_authorization {
        secure_url(device.as_str())?;
    }
    let userinfo = metadata
        .userinfo_endpoint()
        .map(|userinfo| secure_url(userinfo.as_str()))
        .transpose()?;
    Ok(Endpoints {
        token: token.clone(),
        authorization: authorization.clone(),
        device_authorization,
        jwks: secure_url(metadata.jwks_uri().as_str())?,
        userinfo,
    })
}

/// Parse a URL that credentials may be sent to.
///
/// Accepts HTTPS, and plain HTTP only for loopback development hosts.
/// Rejects embedded credentials and fragments.
///
/// # Errors
/// Returns [`AuthError::Unavailable`] for any other URL.
pub fn secure_url(value: &str) -> Result<url::Url, AuthError> {
    let url = url::Url::parse(value.trim()).map_err(|_| AuthError::Unavailable)?;
    let secure = url.scheme() == "https" || (url.scheme() == "http" && is_loopback(&url));
    if !secure
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(AuthError::Unavailable);
    }
    Ok(url)
}

/// Check that a server URL may carry a bearer token: `wss`/`https` to any
/// host, `ws`/`http` only to a loopback development host.
///
/// # Errors
/// Returns [`AuthError::Unavailable`] for any other URL or one with embedded
/// credentials.
pub fn secure_transport(value: &str) -> Result<(), AuthError> {
    let url = url::Url::parse(value.trim()).map_err(|_| AuthError::Unavailable)?;
    let secure = match url.scheme() {
        "wss" | "https" => true,
        "ws" | "http" => is_loopback(&url),
        _ => false,
    };
    if !secure || url.host().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err(AuthError::Unavailable);
    }
    Ok(())
}

fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(host)) => host == "localhost",
        None => false,
    }
}

/// Read a successful JSON response body of at most 1 MiB.
///
/// # Errors
/// Returns [`AuthError::Unavailable`] for an error status, an oversized body,
/// or invalid JSON.
pub async fn read_json(mut response: reqwest::Response) -> Result<Value, AuthError> {
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|length| length > 1_048_576)
    {
        return Err(AuthError::Unavailable);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| AuthError::Unavailable)? {
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(AuthError::Unavailable);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| AuthError::Unavailable)
}

pub(crate) fn http_client(timeout: Duration) -> Result<reqwest::Client, AuthError> {
    let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    let builder = if timeout.is_zero() {
        builder
    } else {
        builder.timeout(timeout)
    };
    builder.build().map_err(|_| AuthError::Unavailable)
}

pub(crate) struct CachedToken {
    pub(crate) token: String,
    pub(crate) renew_at: Instant,
}

pub(crate) fn cache_entry(
    response: &impl TokenResponse<TokenType = BasicTokenType>,
    started: Instant,
) -> Result<CachedToken, AuthError> {
    let token = response.access_token().secret();
    let lifetime = response
        .expires_in()
        .filter(|lifetime| !lifetime.is_zero())
        .ok_or(AuthError::Unavailable)?;
    if token.is_empty()
        || token.len() > MAX_TOKEN_BYTES
        || *response.token_type() != BasicTokenType::Bearer
    {
        return Err(AuthError::Unavailable);
    }
    if started.elapsed() >= lifetime {
        return Err(AuthError::Expired);
    }
    let margin = Duration::from_secs((lifetime.as_secs() / 10).clamp(1, 30));
    let renew_at = started
        .checked_add(lifetime.saturating_sub(margin))
        .ok_or(AuthError::Unavailable)?;
    Ok(CachedToken {
        token: token.clone(),
        renew_at,
    })
}

pub(crate) const fn bearer(token: String) -> Credentials {
    Credentials {
        bearer: Some(token),
    }
}
