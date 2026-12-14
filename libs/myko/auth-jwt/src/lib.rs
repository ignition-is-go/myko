//! Server-side verification of JWT access tokens from an external OAuth 2.0
//! authorization server.
//!
//! Use this crate when a Myko server, or any HTTP API, accepts bearer tokens
//! that another system issued. [`JwtAuthenticator`] implements
//! [`Authenticator`], so it plugs straight into a
//! [`MykoAuthProvider`](myko_auth::MykoAuthProvider).
//!
//! A verifier accepts an RS256 token only when its issuer, audience, expiry
//! and signature check out. The audience is the API the server protects,
//! the same value clients ask for with `myko_auth_client::TargetResource`.
//! Signing keys come from the `jwks_uri` of the issuer's `OpenID Connect`
//! discovery document and are cached. ID tokens are never accepted as API
//! credentials. A token from a client acting for itself (RFC 9068, or Auth0's
//! `gty: client-credentials` and `{client id}@clients` subject) becomes a
//! service principal; every other token is a user.
//!
//! [`EmailDomains`] admits users by the verified email their OIDC `UserInfo`
//! reports. The verifier then asks the `UserInfo` endpoint once per token and
//! keeps the answer until the token expires. Tokens must therefore carry the
//! `openid` and `email` scopes; an MCP endpoint can require them with
//! [`OAuthResource::with_required_scopes`](myko_auth::OAuthResource::with_required_scopes).
//!
//! The crate never reads environment variables. It is native-only, like
//! `myko-auth-client`, whose [`Provider`] it shares for discovery.
//!
//! # Example
//!
//! Verify tokens issued for `https://api.example.com` and admit people from
//! `example.com` only:
//!
//! ```
//! use std::sync::Arc;
//!
//! use myko_auth::{
//!     AuthError, AuthenticatedIdentity, AuthorizationRequest, Authorizer, MykoAuthProvider,
//!     Timeouts,
//! };
//! use myko_auth_client::{Provider, TargetResource};
//! use myko_auth_jwt::{EmailDomains, JwtAuthenticator};
//!
//! // Stands in for the app's policy, such as `myko_auth::ScopedAuthorizer`.
//! struct AnyVerifiedCaller;
//! impl Authorizer for AnyVerifiedCaller {
//!     fn authorize(
//!         &self,
//!         _identity: &AuthenticatedIdentity,
//!         _request: AuthorizationRequest<'_>,
//!     ) -> Result<(), AuthError> {
//!         Ok(())
//!     }
//! }
//!
//! let provider = Provider::new("https://login.example.com/", Timeouts::default())?
//!     .with_target(TargetResource::Audience("https://api.example.com".into()));
//! let verifier = JwtAuthenticator::for_provider(&provider)?
//!     .with_email_domains(EmailDomains::new(["example.com"])?);
//! let auth = MykoAuthProvider::new(Arc::new(verifier), Arc::new(AnyVerifiedCaller));
//! # drop(auth);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod admission;
#[cfg(test)]
#[path = "../../auth-client/tests/support/mod.rs"]
mod test_support;

use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures::future::BoxFuture;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde_json::Value;
use tokio::sync::Mutex;

use admission::UserInfoCache;
pub use admission::{EmailDomains, EmailDomainsError, normalize_email, verified_email};

use myko_auth::{
    AuthError, AuthenticatedIdentity, Authenticator, Credentials, Principal, PrincipalKind,
    Timeouts,
};
use myko_auth_client::{MAX_TOKEN_BYTES, Provider, read_json, secure_url};

const KEY_TTL: Duration = Duration::from_mins(10);
const REFRESH_COOLDOWN: Duration = Duration::from_secs(30);
const MAX_KEYS: usize = 128;

struct KeyCache {
    keys: JwkSet,
    fetched_at: Option<Instant>,
    last_attempt: Option<Instant>,
}

impl KeyCache {
    const fn new(keys: JwkSet, fetched_at: Option<Instant>) -> Self {
        Self {
            keys,
            fetched_at,
            last_attempt: fetched_at,
        }
    }
}

#[derive(Clone)]
enum Jwks {
    Uri(url::Url),
    Discovered(Provider),
}

/// Verifies RS256 API access tokens with cached signing keys.
///
/// Keys refresh after ten minutes. Unknown key IDs trigger at most one refresh
/// per thirty seconds. A stale cache fails closed when refreshing fails.
/// Clones and [`for_audience`](Self::for_audience) share the key cache and
/// the `UserInfo` cache.
#[derive(Clone)]
pub struct JwtAuthenticator {
    issuer: String,
    audience: String,
    http: reqwest::Client,
    jwks: Jwks,
    keys: Arc<Mutex<KeyCache>>,
    is_service: fn(&Value, &str, Option<&str>) -> bool,
    user_info: UserInfoCache,
}

/// A user's access token and the OIDC `UserInfo` the authorization server
/// returned for it.
#[derive(Clone, Debug)]
pub struct VerifiedUser {
    pub identity: AuthenticatedIdentity,
    pub user_info: Value,
}

impl JwtAuthenticator {
    /// Verify access tokens `provider` issues for its target API, with signing
    /// keys from the `jwks_uri` of its discovery document.
    ///
    /// # Errors
    /// Returns [`AuthError::Unavailable`] when the provider has no target API.
    pub fn for_provider(provider: &Provider) -> Result<Self, AuthError> {
        let audience = provider.target().api().ok_or(AuthError::Unavailable)?;
        Ok(Self::build(
            provider.issuer().to_owned(),
            audience,
            provider.http().clone(),
            Jwks::Discovered(provider.clone()),
            Some(provider.clone()),
        ))
    }

    /// Verify tokens from `issuer` for `audience` with signing keys from an
    /// explicitly trusted key endpoint. The issuer is compared exactly.
    /// Loopback HTTP is permitted for local providers; others require HTTPS.
    ///
    /// # Errors
    /// Rejects unsafe URLs or an empty audience.
    pub fn with_jwks_uri(
        issuer: &str,
        audience: &str,
        jwks_uri: &str,
        timeouts: Timeouts,
    ) -> Result<Self, AuthError> {
        let issuer_url = secure_url(issuer)?;
        let jwks_uri = secure_url(jwks_uri)?;
        if issuer_url.query().is_some() || jwks_uri.query().is_some() {
            return Err(AuthError::Unavailable);
        }
        if audience.trim().is_empty() {
            return Err(AuthError::Unavailable);
        }
        let discovery = Provider::new(issuer, timeouts)?;
        Ok(Self::build(
            issuer.to_owned(),
            audience,
            discovery.http().clone(),
            Jwks::Uri(jwks_uri),
            Some(discovery),
        ))
    }

    fn build(
        issuer: String,
        audience: &str,
        http: reqwest::Client,
        jwks: Jwks,
        discovery: Option<Provider>,
    ) -> Self {
        Self {
            issuer,
            audience: audience.to_owned(),
            http,
            jwks,
            keys: Arc::new(Mutex::new(KeyCache::new(JwkSet { keys: Vec::new() }, None))),
            is_service,
            user_info: UserInfoCache::new(discovery, None),
        }
    }

    /// Admit user principals only when the authorization server's `UserInfo`
    /// reports a verified email in one of `domains`, or any verified email
    /// when `domains` is empty. Service principals are
    /// not affected.
    ///
    /// Authentication then asks the `UserInfo` endpoint named by the issuer's
    /// discovery document, with the access token, once per token; the answer
    /// is kept until the token expires. A user outside the domains, with an
    /// unverified email or none, is refused with [`AuthError::Forbidden`];
    /// a `UserInfo` outage fails closed with [`AuthError::Unavailable`]. Tokens
    /// must therefore be granted the `openid` and `email` scopes.
    #[must_use]
    pub fn with_email_domains(mut self, domains: EmailDomains) -> Self {
        self.user_info = self.user_info.with_domains(Some(domains));
        self
    }

    /// Classify principals as `myko-auth0` 7.1 did: a service is any token with
    /// `gty: client-credentials` or a subject ending in `@clients`. Kept for
    /// the deprecated `myko-auth0` types; new code uses the default rule.
    #[doc(hidden)]
    #[must_use]
    pub fn with_legacy_auth0_service_rule(mut self) -> Self {
        self.is_service = is_legacy_auth0_service;
        self
    }

    /// Fetch signing keys with the caller's HTTP trust roots and policy.
    #[must_use]
    pub fn with_http_client(mut self, http: reqwest::Client) -> Self {
        self.user_info = self.user_info.with_http(http.clone());
        self.http = http;
        self
    }

    /// Seed keys from a trusted source, such as an app's startup key fetch.
    /// The same expiry and refresh rules apply to seeded and downloaded keys.
    ///
    /// # Errors
    /// Rejects more than 128 keys.
    pub fn with_keys(mut self, keys: JwkSet) -> Result<Self, AuthError> {
        if keys.keys.len() > MAX_KEYS {
            return Err(AuthError::Unavailable);
        }
        self.keys = Arc::new(Mutex::new(KeyCache::new(keys, Some(Instant::now()))));
        Ok(self)
    }

    /// Bind another expected audience while sharing the signing-key cache.
    /// # Errors
    /// Rejects an empty audience.
    pub fn for_audience(&self, audience: &str) -> Result<Self, AuthError> {
        if audience.trim().is_empty() {
            return Err(AuthError::Unavailable);
        }
        let mut verifier = self.clone();
        audience.clone_into(&mut verifier.audience);
        Ok(verifier)
    }

    /// The exact issuer that verified tokens must carry.
    #[must_use]
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    async fn key(&self, kid: &str) -> Result<DecodingKey, AuthError> {
        let mut cache = self.keys.lock().await;
        let fresh = cache.fetched_at.is_some_and(|at| at.elapsed() < KEY_TTL);
        if fresh && let Some(key) = cache.keys.find(kid) {
            return decoding_key(key);
        }
        if cache
            .last_attempt
            .is_some_and(|at| at.elapsed() < REFRESH_COOLDOWN)
        {
            return Err(if fresh {
                AuthError::Unauthenticated
            } else {
                AuthError::Unavailable
            });
        }
        cache.last_attempt = Some(Instant::now());
        cache.keys = self.fetch_keys().await?;
        cache.fetched_at = Some(Instant::now());
        cache
            .keys
            .find(kid)
            .ok_or(AuthError::Unauthenticated)
            .and_then(decoding_key)
    }

    async fn fetch_keys(&self) -> Result<JwkSet, AuthError> {
        let uri = match &self.jwks {
            Jwks::Uri(uri) => uri.clone(),
            Jwks::Discovered(provider) => provider.jwks_uri().await?,
        };
        let response = self
            .http
            .get(uri)
            .send()
            .await
            .map_err(|_| AuthError::Unavailable)?;
        let keys: JwkSet = serde_json::from_value(read_json(response).await?)
            .map_err(|_| AuthError::Unavailable)?;
        if keys.keys.is_empty()
            || keys.keys.len() > MAX_KEYS
            || !keys.keys.iter().any(|key| decoding_key(key).is_ok())
        {
            return Err(AuthError::Unavailable);
        }
        Ok(keys)
    }

    /// Load trusted signing keys before accepting traffic.
    /// # Errors
    /// Rejects unavailable or invalid key documents.
    pub async fn preload(&self) -> Result<(), AuthError> {
        let mut cache = self.keys.lock().await;
        cache.last_attempt = Some(Instant::now());
        cache.keys = self.fetch_keys().await?;
        cache.fetched_at = Some(Instant::now());
        drop(cache);
        Ok(())
    }

    /// Verify signature, signing-key restrictions, issuer, audience, expiry and not-before.
    /// # Errors
    /// Rejects invalid credentials or unavailable signing-key authority.
    pub async fn verify_claims(&self, token: &str) -> Result<Value, AuthError> {
        self.verify_claims_for(token, &[self.audience.as_str()])
            .await
    }

    async fn verify_claims_for(&self, token: &str, audiences: &[&str]) -> Result<Value, AuthError> {
        if audiences.is_empty() || audiences.iter().any(|audience| audience.trim().is_empty()) {
            return Err(AuthError::Unavailable);
        }
        if token.len() > MAX_TOKEN_BYTES {
            return Err(AuthError::Unauthenticated);
        }
        let header = decode_header(token).map_err(|_| AuthError::Unauthenticated)?;
        if header.alg != Algorithm::RS256 {
            return Err(AuthError::Unauthenticated);
        }
        let kid = header
            .kid
            .filter(|s| !s.is_empty())
            .ok_or(AuthError::Unauthenticated)?;
        let key = self.key(&kid).await?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = 0;
        validation.validate_nbf = true;
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.set_issuer(&[self.issuer.as_str()]);
        validation.set_audience(audiences);
        let claims = decode::<Value>(token, &key, &validation)
            .map_err(|error| {
                if matches!(
                    error.kind(),
                    jsonwebtoken::errors::ErrorKind::ExpiredSignature
                ) {
                    AuthError::Expired
                } else {
                    AuthError::Unauthenticated
                }
            })?
            .claims;
        if claims
            .get("sub")
            .and_then(Value::as_str)
            .is_none_or(|subject| subject.trim().is_empty())
        {
            return Err(AuthError::Unauthenticated);
        }
        Ok(claims)
    }

    /// Enforce OIDC authorized-party and nonce binding in addition to JWT validation.
    /// # Errors
    /// Rejects tokens for another client or login transaction.
    pub async fn verify_id_token(
        &self,
        token: &str,
        nonce: Option<&str>,
    ) -> Result<Value, AuthError> {
        let claims = self.verify_claims(token).await?;
        let azp = claims.get("azp").and_then(Value::as_str);
        if azp.is_some_and(|azp| azp != self.audience)
            || (claims
                .get("aud")
                .and_then(Value::as_array)
                .is_some_and(|aud| aud.len() > 1)
                && azp != Some(self.audience.as_str()))
            || nonce.is_some_and(|nonce| claims.get("nonce").and_then(Value::as_str) != Some(nonce))
        {
            return Err(AuthError::Unauthenticated);
        }
        Ok(claims)
    }

    /// Authenticate a user's access token and read the user's OIDC `UserInfo`
    /// with it. With [`with_email_domains`](Self::with_email_domains), only
    /// admitted users pass. The answer is cached until the token expires.
    ///
    /// # Errors
    /// As [`Authenticator::authenticate`], and [`AuthError::Forbidden`] for a
    /// service principal, which has no `UserInfo`.
    pub async fn verify_user(&self, token: &str) -> Result<VerifiedUser, AuthError> {
        let identity = self
            .verify(Credentials {
                bearer: Some(token.to_owned()),
            })
            .await?;
        if identity.principal.kind != PrincipalKind::User {
            return Err(AuthError::Forbidden);
        }
        let user_info = self
            .user_info
            .get(
                &self.http,
                token,
                &identity.principal.subject,
                identity.expires_at,
            )
            .await?;
        Ok(VerifiedUser {
            identity,
            user_info: Value::clone(&user_info),
        })
    }

    async fn verify(&self, credentials: Credentials) -> Result<AuthenticatedIdentity, AuthError> {
        self.verify_for(credentials, &[self.audience.as_str()])
            .await
    }

    async fn verify_for(
        &self,
        credentials: Credentials,
        audiences: &[&str],
    ) -> Result<AuthenticatedIdentity, AuthError> {
        let token = credentials.bearer.ok_or(AuthError::Unauthenticated)?;
        let claims = self.verify_claims_for(&token, audiences).await?;
        let subject = claims
            .get("sub")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or(AuthError::Unauthenticated)?
            .to_owned();
        let exp = claims
            .get("exp")
            .and_then(Value::as_u64)
            .ok_or(AuthError::Unauthenticated)?;
        let expires_at = UNIX_EPOCH
            .checked_add(Duration::from_secs(exp))
            .ok_or(AuthError::Unauthenticated)?;
        if expires_at <= SystemTime::now() {
            return Err(AuthError::Expired);
        }
        let client_id = claims
            .get("azp")
            .or_else(|| claims.get("client_id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let kind = if (self.is_service)(&claims, &subject, client_id.as_deref()) {
            PrincipalKind::Service
        } else {
            PrincipalKind::User
        };
        if kind == PrincipalKind::User && self.user_info.admits_by_email() {
            self.user_info
                .get(&self.http, &token, &subject, expires_at)
                .await?;
        }
        let scopes = claims
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        Ok(AuthenticatedIdentity {
            user_id: None,
            principal: Principal {
                issuer: self.issuer.clone(),
                subject,
                kind,
            },
            client_id,
            scopes,
            delegation: Vec::new(),
            claims,
            expires_at,
        })
    }
}

/// Whether a token was issued to a client acting for itself rather than for a user.
///
/// RFC 9068 gives a client-credentials token the client's own ID as subject.
/// Auth0 writes the subject as `{client id}@clients` and marks the grant with
/// `gty: client-credentials`. Any of these makes the principal a service.
fn is_service(claims: &Value, subject: &str, client_id: Option<&str>) -> bool {
    claims.get("gty").and_then(Value::as_str) == Some("client-credentials")
        || client_id.is_some_and(|id| subject == id || subject.strip_suffix("@clients") == Some(id))
}

fn is_legacy_auth0_service(claims: &Value, subject: &str, _client_id: Option<&str>) -> bool {
    claims.get("gty").and_then(Value::as_str) == Some("client-credentials")
        || subject.ends_with("@clients")
}

fn decoding_key(jwk: &jsonwebtoken::jwk::Jwk) -> Result<DecodingKey, AuthError> {
    let value = serde_json::to_value(jwk).map_err(|_| AuthError::Unauthenticated)?;
    if value.get("kty").and_then(Value::as_str) != Some("RSA")
        || value.get("alg").is_some_and(|v| v != "RS256")
        || value.get("use").is_some_and(|v| v != "sig")
        || value.get("key_ops").is_some_and(|v| {
            !v.as_array()
                .is_some_and(|ops| ops.iter().any(|op| op == "verify"))
        })
    {
        return Err(AuthError::Unauthenticated);
    }
    DecodingKey::from_jwk(jwk).map_err(|_| AuthError::Unauthenticated)
}

impl Authenticator for JwtAuthenticator {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(self.verify(credentials))
    }

    fn authenticate_for<'a>(
        &'a self,
        credentials: Credentials,
        audience: &'a str,
    ) -> BoxFuture<'a, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async move {
            if audience == self.audience {
                return self.verify(credentials).await;
            }
            self.for_audience(audience)?.verify(credentials).await
        })
    }

    fn authenticate_for_any<'a>(
        &'a self,
        credentials: Credentials,
        audiences: &'a [String],
    ) -> BoxFuture<'a, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async move {
            let audiences: Vec<&str> = audiences.iter().map(String::as_str).collect();
            self.verify_for(credentials, &audiences).await
        })
    }
}
