#![allow(deprecated)]
use std::fmt;

use futures::future::BoxFuture;
use myko_auth::{AuthError, CredentialProvider, Credentials};
use myko_auth_client::{
    ClientAuth, ClientCredentials, Provider, Secret, ServiceAccount, TargetResource,
};

use crate::{LEGACY_TIMEOUTS, tenant_issuer};

/// Obtains API access tokens using Auth0's client credentials grant.
///
/// Clones share the token cache. Reconnects reuse a valid token and renew it
/// before expiry. The client secret is sent only to the tenant's token endpoint.
#[deprecated(
    since = "7.2.0",
    note = "use `myko_auth_client::Provider::new(issuer, timeouts)?.with_target(TargetResource::Audience(api)).client_credentials(account).with_client_auth(ClientAuth::Post)`"
)]
#[derive(Clone)]
pub struct Auth0ClientCredentials {
    issuer: String,
    inner: ClientCredentials,
}

impl fmt::Debug for Auth0ClientCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Auth0ClientCredentials")
            .field("issuer", &self.issuer)
            .field("inner", &self.inner)
            .finish()
    }
}

impl Auth0ClientCredentials {
    /// Creates a machine credential provider for the configured API.
    ///
    /// # Errors
    /// Returns an error for invalid configuration or empty client credentials.
    pub fn new(
        issuer: &str,
        audience: &str,
        client_id: String,
        client_secret: String,
    ) -> Result<Self, AuthError> {
        let issuer = tenant_issuer(issuer, audience)?;
        let provider = Provider::new(issuer.as_str(), LEGACY_TIMEOUTS)?
            .with_target(TargetResource::Audience(audience.to_owned()));
        Self::from_provider(&provider, client_id, client_secret)
    }

    fn from_provider(
        provider: &Provider,
        client_id: String,
        client_secret: String,
    ) -> Result<Self, AuthError> {
        let account = ServiceAccount::new(client_id, Secret::new(client_secret))?;
        Ok(Self {
            issuer: provider.issuer().to_owned(),
            inner: provider
                .client_credentials(account)
                .with_client_auth(ClientAuth::Post),
        })
    }

    /// Restricts the requested token to these space-separated API scopes.
    #[must_use]
    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.inner = self.inner.with_scope(scope);
        self
    }
}

impl CredentialProvider for Auth0ClientCredentials {
    fn credentials(&self) -> BoxFuture<'_, Result<Credentials, AuthError>> {
        self.inner.credentials()
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::support::{FakeAs, Reply, Result};

    async fn fixture(
        replies: impl IntoIterator<Item = Reply>,
    ) -> Result<(Auth0ClientCredentials, FakeAs)> {
        let server = FakeAs::start().await?;
        server.script("/token", replies);
        let provider = Provider::new(&server.issuer, LEGACY_TIMEOUTS)?
            .with_target(TargetResource::Audience("myko-api".into()));
        let credentials = Auth0ClientCredentials::from_provider(
            &provider,
            "machine-1".to_owned(),
            "fixture-secret".to_owned(),
        )?;
        Ok((credentials, server))
    }

    #[tokio::test]
    async fn repeated_connections_share_cached_machine_credentials() -> Result {
        let (provider, server) = fixture([Reply::token("first-token", None, 60)]).await?;
        assert_eq!(
            provider.credentials().await?.bearer.as_deref(),
            Some("first-token")
        );
        assert_eq!(
            provider.clone().credentials().await?.bearer.as_deref(),
            Some("first-token")
        );
        let requests = server.requests("/token");
        let [request] = requests.as_slice() else {
            return Err("expected one token request".into());
        };
        assert_eq!(
            request.form("grant_type").as_deref(),
            Some("client_credentials")
        );
        assert_eq!(request.form("audience").as_deref(), Some("myko-api"));
        assert_eq!(request.form("client_id").as_deref(), Some("machine-1"));
        assert_eq!(
            request.form("client_secret").as_deref(),
            Some("fixture-secret")
        );
        Ok(())
    }

    #[tokio::test]
    async fn tokens_inside_renewal_margin_are_replaced() -> Result {
        let (provider, server) = fixture([
            Reply::token("first-token", None, 1),
            Reply::token("second-token", None, 1),
        ])
        .await?;
        assert_eq!(
            provider.credentials().await?.bearer.as_deref(),
            Some("first-token")
        );
        assert_eq!(
            provider.credentials().await?.bearer.as_deref(),
            Some("second-token")
        );
        assert_eq!(server.requests("/token").len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn zero_lifetime_tokens_are_rejected() -> Result {
        let (provider, _server) = fixture([Reply::token("invalid-token", None, 0)]).await?;
        assert!(matches!(
            provider.credentials().await,
            Err(AuthError::Unavailable)
        ));
        Ok(())
    }
}
