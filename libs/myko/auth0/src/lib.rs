//! Auth0 verifies identity. The consuming app supplies local authorization.
//!
//! Auth0 is a standard OAuth 2.0 and OIDC provider, so token acquisition and
//! verification live in `myko-auth`: build a [`myko_auth::client::Provider`]
//! for the tenant's issuer with [`TargetResource::Audience`] set to the API
//! identifier. This crate keeps Auth0's hosted login methods in [`login`] and
//! deprecated aliases of the earlier Auth0-specific types.
//!
//! [`TargetResource::Audience`]: myko_auth::client::TargetResource::Audience
use std::time::Duration;

use futures::future::BoxFuture;
use jsonwebtoken::jwk::JwkSet;
use myko_auth::{
    AuthError, AuthenticatedIdentity, Authenticator, Credentials, Timeouts, jwt::JwtAuthenticator,
};
use serde_json::Value;

#[cfg(feature = "client-credentials")]
mod machine;
#[cfg(feature = "client-credentials")]
#[allow(deprecated)]
pub use machine::Auth0ClientCredentials;

pub mod login;

#[cfg(test)]
#[path = "../../auth/tests/support/mod.rs"]
mod support;

/// The limits the deprecated types have always used.
const LEGACY_TIMEOUTS: Timeouts = Timeouts {
    http: Duration::from_secs(10),
    interactive: Duration::ZERO,
};

/// An Auth0 tenant issuer: an HTTPS origin, written with the trailing slash
/// Auth0 puts in `iss`.
fn tenant_issuer(issuer: &str, audience: &str) -> Result<reqwest::Url, AuthError> {
    let mut url = reqwest::Url::parse(issuer).map_err(|_| AuthError::Unavailable)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
        || audience.trim().is_empty()
    {
        return Err(AuthError::Unavailable);
    }
    url.set_path("/");
    Ok(url)
}

/// Verifies RS256 API access tokens using cached Auth0 signing keys.
#[deprecated(
    since = "7.2.0",
    note = "use `myko_auth::jwt::JwtAuthenticator`, from `Provider::verifier` or `JwtAuthenticator::with_jwks_uri`"
)]
#[derive(Clone)]
pub struct Auth0Authenticator(JwtAuthenticator);

/// General RS256/OIDC verification using an explicitly trusted JWKS endpoint.
#[deprecated(since = "7.2.0", note = "use `myko_auth::jwt::JwtAuthenticator`")]
#[allow(deprecated)]
pub type JwtVerifier = Auth0Authenticator;

#[allow(deprecated)]
impl Auth0Authenticator {
    /// `issuer` is an HTTPS tenant origin. `audience` is the API identifier.
    ///
    /// # Errors
    /// Returns an error for invalid configuration or HTTP client setup.
    pub fn new(issuer: &str, audience: &str) -> Result<Self, AuthError> {
        let issuer = tenant_issuer(issuer, audience)?;
        let jwks = issuer
            .join(".well-known/jwks.json")
            .map_err(|_| AuthError::Unavailable)?;
        Self::with_jwks_uri(issuer.as_str(), audience, jwks.as_str())
    }

    /// Seeds keys from a trusted source, such as an app's startup key fetch.
    /// The same expiry and refresh rules apply to seeded and downloaded keys.
    ///
    /// # Errors
    /// Returns an error for invalid configuration or more than 128 keys.
    pub fn with_jwks(issuer: &str, audience: &str, keys: JwkSet) -> Result<Self, AuthError> {
        Ok(Self(Self::new(issuer, audience)?.0.with_keys(keys)?))
    }

    /// Configure a trusted OIDC signing-key endpoint. Loopback HTTP is permitted
    /// for local providers; production endpoints require HTTPS.
    /// # Errors
    /// Rejects unsafe endpoint configuration or an empty audience.
    pub fn with_jwks_uri(issuer: &str, audience: &str, jwks_uri: &str) -> Result<Self, AuthError> {
        JwtAuthenticator::with_jwks_uri(issuer, audience, jwks_uri, LEGACY_TIMEOUTS)
            .map(|verifier| Self(verifier.with_legacy_auth0_service_rule()))
    }

    /// Configure a trusted key endpoint using the caller's HTTP trust roots and policy.
    /// # Errors
    /// Rejects unsafe endpoint configuration or an empty audience.
    pub fn with_jwks_uri_and_client(
        issuer: &str,
        audience: &str,
        jwks_uri: &str,
        client: reqwest::Client,
    ) -> Result<Self, AuthError> {
        Ok(Self(
            Self::with_jwks_uri(issuer, audience, jwks_uri)?
                .0
                .with_http_client(client),
        ))
    }

    /// Bind another expected audience while sharing the signing-key cache.
    /// # Errors
    /// Rejects an empty audience.
    pub fn for_audience(&self, audience: &str) -> Result<Self, AuthError> {
        self.0.for_audience(audience).map(Self)
    }

    /// Load trusted signing keys before accepting traffic.
    /// # Errors
    /// Rejects unavailable or invalid key documents.
    pub async fn preload(&self) -> Result<(), AuthError> {
        self.0.preload().await
    }

    /// Verify signature, signing-key restrictions, issuer, audience, expiry and not-before.
    /// # Errors
    /// Rejects invalid credentials or unavailable signing-key authority.
    pub async fn verify_claims(&self, token: &str) -> Result<Value, AuthError> {
        self.0.verify_claims(token).await
    }

    /// Enforce OIDC authorized-party and nonce binding in addition to JWT validation.
    /// # Errors
    /// Rejects tokens for another client or login transaction.
    pub async fn verify_id_token(
        &self,
        token: &str,
        nonce: Option<&str>,
    ) -> Result<Value, AuthError> {
        self.0.verify_id_token(token, nonce).await
    }
}

#[allow(deprecated)]
impl From<Auth0Authenticator> for JwtAuthenticator {
    fn from(authenticator: Auth0Authenticator) -> Self {
        authenticator.0
    }
}

#[allow(deprecated)]
impl Authenticator for Auth0Authenticator {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>> {
        self.0.authenticate(credentials)
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
#[allow(deprecated)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};

    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

    #[tokio::test]
    async fn login_discovery_and_signing_keys_share_the_supplied_http_client() -> Result {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let issuer = format!("http://{}/", listener.local_addr()?);
        let source = issuer.clone();
        let server = tokio::spawn(async move {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().await?;
                let mut bytes = [0u8; 4096];
                let n = stream.read(&mut bytes).await?;
                let request = std::str::from_utf8(bytes.get(..n).ok_or("request")?)?;
                assert!(
                    request
                        .to_ascii_lowercase()
                        .contains("x-provider-policy: fixture\r\n")
                );
                let body = if index == 0 {
                    assert!(request.starts_with("GET /.well-known/openid-configuration "));
                    serde_json::json!({"issuer":source,"jwks_uri":format!("{source}keys")})
                        .to_string()
                } else {
                    assert!(request.starts_with("GET /keys "));
                    include_str!("../tests/fixtures/jwks.json").to_owned()
                };
                stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
            }
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        });
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-provider-policy",
            reqwest::header::HeaderValue::from_static("fixture"),
        );
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(5))
            .build()?;
        login::LoginProvider::discover(
            login::LoginConfig {
                issuer,
                client_id: "client".into(),
                client_secret: "secret".into(),
            },
            http,
        )
        .await?;
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn downloaded_keys_are_cached_and_unknown_keys_cannot_force_repeated_fetches() -> Result {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let mut bytes = [0u8; 4096];
            let n = stream.read(&mut bytes).await?;
            assert!(
                std::str::from_utf8(bytes.get(..n).ok_or("request")?)?
                    .starts_with("GET /.well-known/jwks.json HTTP/1.1\r\n")
            );
            let body = include_str!("../tests/fixtures/jwks.json");
            stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        });
        let provider = Auth0Authenticator::with_jwks_uri(
            &format!("http://{address}/"),
            "myko-api",
            &format!("http://{address}/.well-known/jwks.json"),
        )?;
        let claims = serde_json::json!({"iss":format!("http://{address}/"),"aud":"myko-api","sub":"user-1","exp":SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs().saturating_add(300)});
        let key = EncodingKey::from_rsa_pem(include_bytes!("../tests/fixtures/test-key.pem"))?;
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("fixture-key".to_owned());
        let token = encode(&header, &claims, &key)?;
        assert_eq!(
            provider
                .authenticate(Credentials {
                    bearer: Some(token.clone())
                })
                .await?
                .principal
                .subject,
            "user-1"
        );
        server.await??;
        assert_eq!(
            provider
                .authenticate(Credentials {
                    bearer: Some(token)
                })
                .await?
                .principal
                .subject,
            "user-1"
        );
        for kid in ["unknown-a", "unknown-b"] {
            header.kid = Some(kid.to_owned());
            let token = encode(&header, &claims, &key)?;
            assert!(matches!(
                provider
                    .authenticate(Credentials {
                        bearer: Some(token)
                    })
                    .await,
                Err(AuthError::Unauthenticated)
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn service_principals_are_classified_as_in_7_1() -> Result {
        use crate::support::{FakeAs, set, sign};
        use myko_auth::PrincipalKind;

        let server = FakeAs::start().await?;
        let verifier = Auth0Authenticator::with_jwks_uri(
            &server.issuer,
            "myko-api",
            &format!("{}jwks", server.issuer),
        )?;
        let cases = [
            (
                serde_json::json!({"sub": "other@clients", "azp": "app"}),
                PrincipalKind::Service,
            ),
            (
                serde_json::json!({"sub": "x", "gty": "client-credentials"}),
                PrincipalKind::Service,
            ),
            (
                serde_json::json!({"sub": "svc", "azp": "svc"}),
                PrincipalKind::User,
            ),
            (
                serde_json::json!({"sub": "auth0|user", "azp": "app"}),
                PrincipalKind::User,
            ),
        ];
        for (extra, kind) in cases {
            let mut claims = server.claims("myko-api", "")?;
            for (key, value) in extra.as_object().ok_or("object")? {
                set(&mut claims, key, value.clone());
            }
            let identity = verifier
                .authenticate(Credentials {
                    bearer: Some(sign(&claims)?),
                })
                .await?;
            assert_eq!(identity.principal.kind, kind, "{extra}");
        }
        Ok(())
    }
}
