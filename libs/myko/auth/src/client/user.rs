use std::{
    fmt,
    future::Future,
    sync::{
        Arc, Mutex as SyncMutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use futures::future::{BoxFuture, FutureExt as _, Shared};
use oauth2::{
    AsyncHttpClient, AuthType, ClientId, DeviceCodeErrorResponseType, RefreshToken,
    RequestTokenError, Scope, StandardDeviceAuthorizationResponse, TokenResponse,
    basic::{BasicClient, BasicErrorResponseType, BasicTokenResponse},
};
use tokio::sync::{Mutex, Notify, watch};

use super::{
    CachedToken, Provider, StoreKey, TargetResource, TokenStore, bearer, cache_entry, secure_url,
};
use crate::{AuthError, CredentialProvider, Credentials};

mod browser;

/// The standard OIDC scope that asks for a refresh token.
const OFFLINE_ACCESS: &str = "offline_access";

/// A public (secretless) OAuth client that signs users in.
#[derive(Clone, Debug)]
pub struct PublicClient {
    pub client_id: String,
    /// Scopes to request. `offline_access` is always added, so that the
    /// sign-in survives access-token expiry and restarts.
    pub scopes: Vec<String>,
    /// The API to request tokens for; `None` uses the provider's target.
    pub target: Option<TargetResource>,
}

impl PublicClient {
    pub fn new(client_id: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into(),
            scopes: Vec::new(),
            target: None,
        }
    }
}

/// Why a sign-in attempt ended without signing the user in.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SignInFailure {
    /// [`UserSignIn::cancel`] was called or the attempt's future was dropped.
    /// The attempt returns [`AuthError::Unauthenticated`].
    Cancelled,
    /// The interactive time limit or the provider's code lifetime ran out.
    /// The attempt returns [`AuthError::Expired`].
    TimedOut,
    /// The user declined. The attempt returns [`AuthError::Forbidden`].
    Denied,
    /// The authorization server could not be used. The attempt returns
    /// [`AuthError::Unavailable`].
    Provider(String),
}

impl SignInFailure {
    const fn auth_error(&self) -> AuthError {
        match self {
            Self::Cancelled => AuthError::Unauthenticated,
            Self::TimedOut => AuthError::Expired,
            Self::Denied => AuthError::Forbidden,
            Self::Provider(_) => AuthError::Unavailable,
        }
    }

    fn provider(message: &str) -> Self {
        Self::Provider(message.to_owned())
    }
}

/// Progress of the current or most recent sign-in attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SignInPhase {
    /// No attempt has run since construction or sign-out.
    Idle,
    /// An attempt is contacting the authorization server.
    Starting,
    /// The user must act. For the device flow, show `verification_url` and
    /// `user_code`. For the browser flow, open `verification_url` in the
    /// system browser; `user_code` is `None`.
    Waiting {
        verification_url: String,
        /// The verification URL with the code filled in, when the provider
        /// offers one.
        verification_url_complete: Option<String>,
        user_code: Option<String>,
        /// When the attempt stops waiting, if it has a limit.
        expires_at: Option<SystemTime>,
    },
    /// The user is signed in. `persisted` is false when the refresh token is
    /// held only in memory, so the user must sign in again after a restart.
    Complete {
        persisted: bool,
    },
    Failed(SignInFailure),
}

/// Signs a user in with the device flow (RFC 8628) or the system browser
/// with a loopback redirect and PKCE (RFC 8252), and supplies their access
/// tokens.
///
/// One attempt runs at a time: starting another while one runs returns
/// [`AuthError::Unavailable`] and leaves the running attempt alone.
/// [`phases`](Self::phases) reports progress. Clones share the session.
/// Concurrent callers of [`CredentialProvider::credentials`] wait for one
/// token refresh, so a rotating refresh token is never spent twice.
#[derive(Clone)]
pub struct UserSignIn(Arc<Inner>);

struct Inner {
    provider: Provider,
    client_id: ClientId,
    scopes: Vec<Scope>,
    target: TargetResource,
    store: Arc<dyn TokenStore>,
    key: StoreKey,
    session: Mutex<Session>,
    persisted: AtomicBool,
    phase: watch::Sender<SignInPhase>,
    attempt: SyncMutex<Option<Arc<Notify>>>,
    /// The refresh in flight, which every caller that needs a token awaits.
    /// Set and cleared only while `session` is locked.
    refreshing: SyncMutex<Option<Refresh>>,
    /// Bumped by [`UserSignIn::cancel`] and [`UserSignIn::sign_out`]; an
    /// attempt that began in an older generation never installs its grant.
    generation: AtomicU64,
}

/// A token refresh running in its own task, so a caller that gives up
/// cannot cut it short and lose a rotated refresh token.
type Refresh = Shared<BoxFuture<'static, Result<Credentials, AuthError>>>;

#[derive(Default)]
struct Session {
    access: Option<CachedToken>,
    refresh: Option<RefreshToken>,
}

struct Grant {
    response: BasicTokenResponse,
    started: Instant,
}

impl fmt::Debug for UserSignIn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserSignIn")
            .field("issuer", &self.0.provider.issuer())
            .field("client_id", &self.0.client_id.as_str())
            .field("target", &self.0.target)
            .finish_non_exhaustive()
    }
}

impl UserSignIn {
    pub(super) fn new(
        provider: Provider,
        mut client: PublicClient,
        store: Arc<dyn TokenStore>,
    ) -> Result<Self, AuthError> {
        if client.client_id.trim().is_empty() {
            return Err(AuthError::Unavailable);
        }
        if !client.scopes.iter().any(|scope| scope == OFFLINE_ACCESS) {
            client.scopes.push(OFFLINE_ACCESS.to_owned());
        }
        let target = client
            .target
            .clone()
            .unwrap_or_else(|| provider.target().clone());
        Ok(Self(Arc::new(Inner {
            key: StoreKey::derive(provider.issuer(), &client, &target),
            client_id: ClientId::new(client.client_id),
            scopes: client.scopes.into_iter().map(Scope::new).collect(),
            target,
            provider,
            store,
            session: Mutex::default(),
            persisted: AtomicBool::new(false),
            phase: watch::Sender::new(SignInPhase::Idle),
            attempt: SyncMutex::default(),
            refreshing: SyncMutex::default(),
            generation: AtomicU64::new(0),
        })))
    }

    /// Sign in with the device flow: the user approves on another device
    /// using the code in the [`SignInPhase::Waiting`] phase.
    ///
    /// # Errors
    /// See [`SignInFailure`] for how each failure maps to an [`AuthError`].
    /// Returns [`AuthError::Unavailable`] when another attempt is running.
    pub async fn device(&self) -> Result<(), AuthError> {
        self.attempt(self.device_flow()).await
    }

    /// Sign in with the system browser. The app opens the URL from the
    /// [`SignInPhase::Waiting`] phase; the provider redirects back to
    /// `http://127.0.0.1:{callback_port}/oauth/callback`, which must be a
    /// registered callback of the client. Port 0 picks a free port.
    ///
    /// # Errors
    /// As for [`device`](Self::device).
    pub async fn browser(&self, callback_port: u16) -> Result<(), AuthError> {
        self.attempt(browser::flow(&self.0, callback_port)).await
    }

    #[must_use]
    pub fn phases(&self) -> watch::Receiver<SignInPhase> {
        self.0.phase.subscribe()
    }

    /// End the running attempt, if any, as [`SignInFailure::Cancelled`].
    pub fn cancel(&self) {
        self.0.generation.fetch_add(1, Ordering::AcqRel);
        if let Some(cancel) = self
            .0
            .attempt
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            cancel.notify_one();
        }
    }

    /// Resume a sign-in saved by an earlier run.
    ///
    /// # Errors
    /// Returns an error if the token store cannot be read.
    pub async fn restore(&self) -> Result<bool, AuthError> {
        let mut session = self.0.session.lock().await;
        if session.refresh.is_none() {
            session.refresh = self.0.store.load(&self.0.key)?.map(RefreshToken::new);
            self.0.persisted.store(
                session.refresh.is_some() && self.0.store.persistent(),
                Ordering::Release,
            );
        }
        Ok(session.refresh.is_some())
    }

    /// Cancel any attempt and forget the user, here and in the token store.
    ///
    /// # Errors
    /// Returns an error if the store cannot remove the saved token. The
    /// in-memory session is cleared regardless.
    pub async fn sign_out(&self) -> Result<(), AuthError> {
        self.cancel();
        let mut session = self.0.session.lock().await;
        *session = Session::default();
        self.0.persisted.store(false, Ordering::Release);
        self.0.phase.send_replace(SignInPhase::Idle);
        drop(session);
        self.0.store.clear(&self.0.key)
    }

    /// Whether the current sign-in will survive a restart.
    #[must_use]
    pub fn is_persistent(&self) -> bool {
        self.0.persisted.load(Ordering::Acquire)
    }

    async fn attempt(
        &self,
        flow: impl Future<Output = Result<Grant, SignInFailure>>,
    ) -> Result<(), AuthError> {
        let attempt = Attempt::begin(&self.0)?;
        let outcome = tokio::select! {
            result = flow => result,
            () = attempt.cancel.notified() => Err(SignInFailure::Cancelled),
            () = deadline(self.0.provider.timeouts().interactive) => Err(SignInFailure::TimedOut),
        };
        let phase = match outcome {
            Ok(grant) => match self.0.install(&grant, attempt.generation).await {
                Ok(persisted) => SignInPhase::Complete { persisted },
                Err(failure) => SignInPhase::Failed(failure),
            },
            Err(failure) => SignInPhase::Failed(failure),
        };
        let result = match &phase {
            SignInPhase::Failed(failure) => Err(failure.auth_error()),
            _ => Ok(()),
        };
        attempt.finish(phase);
        result
    }

    async fn device_flow(&self) -> Result<Grant, SignInFailure> {
        let inner = &self.0;
        let endpoints = inner.provider.endpoints().await.map_err(|_| {
            SignInFailure::provider("the authorization server's discovery document is unavailable")
        })?;
        let device_url = endpoints.device_authorization.clone().ok_or_else(|| {
            SignInFailure::provider("the authorization server does not offer device sign-in")
        })?;
        let client = BasicClient::new(inner.client_id.clone())
            .set_auth_type(AuthType::RequestBody)
            .set_token_uri(endpoints.token.clone())
            .set_device_authorization_url(device_url);
        let mut request = client
            .exchange_device_code()
            .add_scopes(inner.scopes.clone());
        if let Some((name, value)) = inner.target.param() {
            request = request.add_extra_param(name, value.to_owned());
        }
        let details: StandardDeviceAuthorizationResponse = request
            .request_async(inner.provider.http())
            .await
            .map_err(|_| SignInFailure::provider("the device authorization request failed"))?;
        let insecure = |_| SignInFailure::provider("the verification URL is not secure");
        let verification_url = secure_url(details.verification_uri().as_str())
            .map_err(insecure)?
            .into();
        let verification_url_complete = details
            .verification_uri_complete()
            .map(|url| secure_url(url.secret()).map(Into::into))
            .transpose()
            .map_err(insecure)?;
        inner.phase.send_replace(SignInPhase::Waiting {
            verification_url,
            verification_url_complete,
            user_code: Some(details.user_code().secret().clone()),
            expires_at: SystemTime::now().checked_add(details.expires_in()),
        });
        let poll = TimedHttp {
            http: inner.provider.http(),
            last_sent: SyncMutex::new(Instant::now()),
        };
        let response = client
            .exchange_device_access_token(&details)
            .request_async(&poll, tokio::time::sleep, None)
            .await
            .map_err(|error| match error {
                RequestTokenError::ServerResponse(response) => match response.error() {
                    DeviceCodeErrorResponseType::AccessDenied => SignInFailure::Denied,
                    DeviceCodeErrorResponseType::ExpiredToken => SignInFailure::TimedOut,
                    _ => SignInFailure::provider("the authorization server rejected the sign-in"),
                },
                _ => SignInFailure::provider("the token request failed"),
            })?;
        let started = *poll
            .last_sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(Grant { response, started })
    }

    async fn credentials_now(&self) -> Result<Credentials, AuthError> {
        let session = self.0.session.lock().await;
        if let Some(access) = session
            .access
            .as_ref()
            .filter(|token| Instant::now() < token.renew_at)
        {
            return Ok(bearer(access.token.clone()));
        }
        if session.refresh.is_none() {
            return Err(AuthError::Unauthenticated);
        }
        let refresh = self
            .0
            .refreshing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(|| {
                let task = tokio::spawn(self.0.clone().refresh());
                async move { task.await.unwrap_or(Err(AuthError::Unavailable)) }
                    .boxed()
                    .shared()
            })
            .clone();
        drop(session);
        refresh.await
    }
}

impl Inner {
    async fn refresh(self: Arc<Self>) -> Result<Credentials, AuthError> {
        let mut session = self.session.lock().await;
        let result = self.refresh_session(&mut session).await;
        *self
            .refreshing
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        drop(session);
        result
    }

    async fn refresh_session(&self, session: &mut Session) -> Result<Credentials, AuthError> {
        let refresh = session.refresh.clone().ok_or(AuthError::Unauthenticated)?;
        let endpoints = self.provider.endpoints().await?;
        let client = BasicClient::new(self.client_id.clone())
            .set_auth_type(AuthType::RequestBody)
            .set_token_uri(endpoints.token.clone());
        let started = Instant::now();
        let response = match client
            .exchange_refresh_token(&refresh)
            .request_async(self.provider.http())
            .await
        {
            Ok(response) => response,
            Err(RequestTokenError::ServerResponse(response))
                if *response.error() == BasicErrorResponseType::InvalidGrant =>
            {
                *session = Session::default();
                self.persisted.store(false, Ordering::Release);
                // The token is dead either way; a failed clear only leaves a
                // token that will be refused again.
                let _ = self.store.clear(&self.key);
                return Err(AuthError::Revoked);
            }
            Err(_) => return Err(AuthError::Unavailable),
        };
        let access = cache_entry(&response, started)?;
        if let Some(rotated) = response.refresh_token() {
            session.refresh = Some(rotated.clone());
            self.persist(Some(rotated));
        }
        let credentials = bearer(access.token.clone());
        session.access = Some(access);
        Ok(credentials)
    }

    async fn install(&self, grant: &Grant, generation: u64) -> Result<bool, SignInFailure> {
        let access = cache_entry(&grant.response, grant.started).map_err(|_| {
            SignInFailure::provider("the authorization server returned an unusable token")
        })?;
        let mut session = self.session.lock().await;
        if self.generation.load(Ordering::Acquire) != generation {
            return Err(SignInFailure::Cancelled);
        }
        session.access = Some(access);
        session.refresh = grant.response.refresh_token().cloned();
        let persisted = self.persist(session.refresh.as_ref());
        drop(session);
        Ok(persisted)
    }

    /// Save the refresh token. A failure keeps the session in memory only,
    /// which [`UserSignIn::is_persistent`] reports, and removes the saved
    /// token it replaces, which a rotating provider has already spent.
    fn persist(&self, refresh: Option<&RefreshToken>) -> bool {
        let saved = refresh.map_or_else(
            || self.store.clear(&self.key),
            |token| self.store.save(&self.key, token.secret()),
        );
        if saved.is_err() {
            let _ = self.store.clear(&self.key);
        }
        let persisted = saved.is_ok() && refresh.is_some() && self.store.persistent();
        self.persisted.store(persisted, Ordering::Release);
        persisted
    }
}

impl CredentialProvider for UserSignIn {
    fn credentials(&self) -> BoxFuture<'_, Result<Credentials, AuthError>> {
        Box::pin(self.credentials_now())
    }
}

/// Notes when each request is sent, because a token's lifetime runs from the
/// device-flow poll that was answered with it, not from when the answer
/// arrived.
struct TimedHttp<'a> {
    http: &'a reqwest::Client,
    last_sent: SyncMutex<Instant>,
}

impl<'c> AsyncHttpClient<'c> for TimedHttp<'_> {
    type Error = <reqwest::Client as AsyncHttpClient<'c>>::Error;
    type Future = <reqwest::Client as AsyncHttpClient<'c>>::Future;

    fn call(&'c self, request: oauth2::HttpRequest) -> Self::Future {
        *self
            .last_sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
        self.http.call(request)
    }
}

/// The running attempt. Dropping it unfinished, as when the caller drops the
/// attempt's future, ends the attempt as cancelled.
struct Attempt<'a> {
    inner: &'a Inner,
    cancel: Arc<Notify>,
    generation: u64,
    finished: bool,
}

impl<'a> Attempt<'a> {
    fn begin(inner: &'a Inner) -> Result<Self, AuthError> {
        let mut slot = inner.attempt.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_some() {
            return Err(AuthError::Unavailable);
        }
        let cancel = Arc::new(Notify::new());
        *slot = Some(cancel.clone());
        let generation = inner.generation.load(Ordering::Acquire);
        drop(slot);
        inner.phase.send_replace(SignInPhase::Starting);
        Ok(Self {
            inner,
            cancel,
            generation,
            finished: false,
        })
    }

    /// Free the slot before publishing the outcome, so an observer that
    /// reacts to it can start the next attempt at once.
    fn finish(mut self, phase: SignInPhase) {
        self.release();
        self.inner.phase.send_replace(phase);
        self.finished = true;
    }

    fn release(&self) {
        let mut slot = self
            .inner
            .attempt
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slot
            .as_ref()
            .is_some_and(|cancel| Arc::ptr_eq(cancel, &self.cancel))
        {
            *slot = None;
        }
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.release();
            self.inner
                .phase
                .send_replace(SignInPhase::Failed(SignInFailure::Cancelled));
        }
    }
}

async fn deadline(limit: Duration) {
    if limit.is_zero() {
        std::future::pending::<()>().await;
    } else {
        tokio::time::sleep(limit).await;
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::{Timeouts, client::MemoryStore};

    #[tokio::test]
    async fn a_sign_in_that_completes_after_sign_out_is_dropped()
    -> Result<(), Box<dyn std::error::Error>> {
        let sign_in = Provider::new("https://issuer.example/", Timeouts::default())?
            .user(PublicClient::new("app"), Arc::new(MemoryStore::default()))?;
        let response: BasicTokenResponse = serde_json::from_value(serde_json::json!({
            "access_token": "late",
            "token_type": "Bearer",
            "expires_in": 3600,
            "refresh_token": "late-refresh",
        }))?;
        let signing_out = sign_in.clone();
        // The flow has its grant in hand when the user signs out, the window
        // between the attempt finishing and its grant being installed.
        let flow = async move {
            signing_out
                .sign_out()
                .await
                .map_err(|_| SignInFailure::provider("sign-out failed"))?;
            Ok(Grant {
                response,
                started: Instant::now(),
            })
        };
        assert_eq!(sign_in.attempt(flow).await, Err(AuthError::Unauthenticated));
        assert_eq!(
            sign_in.credentials().await.map(|c| c.bearer),
            Err(AuthError::Unauthenticated)
        );
        Ok(())
    }
}
