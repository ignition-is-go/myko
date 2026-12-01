use std::{fmt, sync::Arc, time::Instant};

use futures::{future::BoxFuture, lock::Mutex};
use oauth2::{AuthType, ClientId, ClientSecret, Scope, basic::BasicClient};

use super::{
    CachedToken, ClientAuth, Provider, ServiceAccount, TargetResource, bearer, cache_entry,
};
use crate::{AuthError, CredentialProvider, Credentials};

/// Obtains access tokens with the OAuth 2.0 client credentials grant (RFC 6749 §4.4).
///
/// The resulting identity is the client itself, with no user. Clones share one
/// token cache, so reconnects reuse a valid token and renew it shortly before
/// expiry. Concurrent callers wait for one token request rather than each
/// sending their own. Applying a configuration builder starts a separate cache
/// for that configuration.
#[derive(Clone)]
pub struct ClientCredentials {
    provider: Provider,
    account: ServiceAccount,
    client_auth: ClientAuth,
    target: TargetResource,
    scopes: Vec<String>,
    token: Arc<Mutex<Option<CachedToken>>>,
}

impl fmt::Debug for ClientCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientCredentials")
            .field("issuer", &self.provider.issuer())
            .field("client_id", &self.account.client_id())
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl ClientCredentials {
    pub(super) fn new(provider: Provider, account: ServiceAccount) -> Self {
        Self {
            target: provider.target().clone(),
            provider,
            account,
            client_auth: ClientAuth::default(),
            scopes: Vec::new(),
            token: Arc::default(),
        }
    }

    #[must_use]
    pub fn with_client_auth(mut self, client_auth: ClientAuth) -> Self {
        self.token = Arc::default();
        self.client_auth = client_auth;
        self
    }

    /// Request tokens for this API instead of the provider's target.
    #[must_use]
    pub fn with_target(mut self, target: TargetResource) -> Self {
        // A reconfigured clone must never reuse a token issued for another scope or target.
        self.token = Arc::default();
        self.target = target;
        self
    }

    /// Restricts the requested token to these space-separated scopes.
    #[must_use]
    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.token = Arc::default();
        self.scopes = scope.into().split_whitespace().map(str::to_owned).collect();
        self
    }

    async fn get(&self) -> Result<Credentials, AuthError> {
        let mut cached = self.token.lock().await;
        if let Some(token) = cached
            .as_ref()
            .filter(|token| Instant::now() < token.renew_at)
        {
            return Ok(bearer(token.token.clone()));
        }
        let endpoints = self.provider.endpoints().await?;
        let client = BasicClient::new(ClientId::new(self.account.client_id().to_owned()))
            .set_client_secret(ClientSecret::new(self.account.secret().expose().to_owned()))
            .set_auth_type(match self.client_auth {
                ClientAuth::Basic => AuthType::BasicAuth,
                ClientAuth::Post => AuthType::RequestBody,
            })
            .set_token_uri(endpoints.token.clone());
        let mut request = client
            .exchange_client_credentials()
            .add_scopes(self.scopes.iter().cloned().map(Scope::new));
        if let Some((name, value)) = self.target.param() {
            request = request.add_extra_param(name, value.to_owned());
        }
        let started = Instant::now();
        let response = request
            .request_async(self.provider.http())
            .await
            .map_err(|_| AuthError::Unavailable)?;
        let entry = cache_entry(&response, started)?;
        let credentials = bearer(entry.token.clone());
        *cached = Some(entry);
        drop(cached);
        Ok(credentials)
    }
}

impl CredentialProvider for ClientCredentials {
    fn credentials(&self) -> BoxFuture<'_, Result<Credentials, AuthError>> {
        Box::pin(self.get())
    }
}
