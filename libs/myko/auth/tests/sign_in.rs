#![cfg(all(feature = "client", not(target_arch = "wasm32")))]
#![allow(clippy::panic_in_result_fn)]

mod support;

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use myko_auth::{
    AuthError, CredentialProvider, Timeouts,
    client::{
        MemoryStore, Provider, PublicClient, SignInFailure, SignInPhase, StoreKey, TargetResource,
        TokenStore, UserSignIn, secure_transport,
    },
};
use serde_json::json;
use support::{FakeAs, Reply, Result};
use tokio::sync::watch;

/// A store that survives restarts, and whose saves or clears can be made to fail.
#[derive(Default)]
struct DiskStore {
    tokens: Mutex<BTreeMap<String, String>>,
    broken: AtomicBool,
    unclearable: AtomicBool,
}

impl DiskStore {
    fn only_token(&self) -> Option<String> {
        let tokens = self.tokens.lock().ok()?;
        (tokens.len() == 1).then(|| tokens.values().next().cloned())?
    }
}

impl TokenStore for DiskStore {
    fn load(&self, key: &StoreKey) -> std::result::Result<Option<String>, AuthError> {
        let tokens = self.tokens.lock().map_err(|_| AuthError::Unavailable)?;
        Ok(tokens.get(key.as_str()).cloned())
    }

    fn save(&self, key: &StoreKey, token: &str) -> std::result::Result<(), AuthError> {
        if self.broken.load(Ordering::Acquire) {
            return Err(AuthError::Unavailable);
        }
        self.tokens
            .lock()
            .map_err(|_| AuthError::Unavailable)?
            .insert(key.as_str().to_owned(), token.to_owned());
        Ok(())
    }

    fn clear(&self, key: &StoreKey) -> std::result::Result<(), AuthError> {
        if self.unclearable.load(Ordering::Acquire) {
            return Err(AuthError::Unavailable);
        }
        self.tokens
            .lock()
            .map_err(|_| AuthError::Unavailable)?
            .remove(key.as_str());
        Ok(())
    }

    fn persistent(&self) -> bool {
        true
    }
}

fn user(server: &FakeAs, timeouts: Timeouts, store: Arc<dyn TokenStore>) -> Result<UserSignIn> {
    let provider = Provider::new(&server.issuer, timeouts)?
        .with_target(TargetResource::Audience("rship-api".into()));
    Ok(provider.user(PublicClient::new("rship-link"), store)?)
}

fn device_reply(server: &FakeAs) -> Reply {
    Reply::json(&json!({
        "device_code": "private-device-code",
        "user_code": "LINK-123",
        "verification_uri": format!("{}activate", server.issuer),
        "verification_uri_complete": format!("{}activate?user_code=LINK-123", server.issuer),
        "expires_in": 60,
        "interval": 1,
    }))
}

async fn wait_for(
    phases: &mut watch::Receiver<SignInPhase>,
    expected: impl Fn(&SignInPhase) -> bool,
) -> Result<SignInPhase> {
    let phase = tokio::time::timeout(Duration::from_secs(10), phases.wait_for(expected))
        .await??
        .clone();
    Ok(phase)
}

async fn bearer(sign_in: &UserSignIn) -> std::result::Result<Option<String>, AuthError> {
    Ok(sign_in.credentials().await?.bearer)
}

/// Sign in through the device flow with immediate approval.
async fn signed_in(server: &FakeAs, store: Arc<dyn TokenStore>) -> Result<UserSignIn> {
    server.script("/device", [device_reply(server)]);
    server.script("/token", [Reply::token("first", Some("refresh-1"), 3600)]);
    let sign_in = user(server, Timeouts::default(), store)?;
    sign_in.device().await?;
    Ok(sign_in)
}

#[tokio::test]
async fn device_sign_in_shows_the_code_and_survives_a_restart() -> Result {
    let server = FakeAs::start().await?;
    server.script("/device", [device_reply(&server)]);
    server.script(
        "/token",
        [
            Reply::error("authorization_pending"),
            Reply::token("first", Some("refresh-1"), 3600),
            Reply::token("second", Some("refresh-2"), 3600),
        ],
    );
    let store = Arc::new(DiskStore::default());
    let sign_in = user(&server, Timeouts::default(), store.clone())?;
    assert_eq!(bearer(&sign_in).await, Err(AuthError::Unauthenticated));
    let mut phases = sign_in.phases();
    assert_eq!(*phases.borrow(), SignInPhase::Idle);

    let attempt = tokio::spawn({
        let sign_in = sign_in.clone();
        async move { sign_in.device().await }
    });
    let waiting = wait_for(&mut phases, |p| matches!(p, SignInPhase::Waiting { .. })).await?;
    let SignInPhase::Waiting {
        verification_url,
        verification_url_complete,
        user_code,
        expires_at,
    } = waiting
    else {
        return Err("not waiting".into());
    };
    assert_eq!(verification_url, format!("{}activate", server.issuer));
    assert_eq!(
        verification_url_complete,
        Some(format!("{}activate?user_code=LINK-123", server.issuer))
    );
    assert_eq!(user_code.as_deref(), Some("LINK-123"));
    assert!(expires_at.is_some());
    attempt.await??;
    assert_eq!(*phases.borrow(), SignInPhase::Complete { persisted: true });
    assert!(sign_in.is_persistent());
    assert_eq!(bearer(&sign_in).await?.as_deref(), Some("first"));

    let restarted = user(&server, Timeouts::default(), store.clone())?;
    assert!(restarted.restore().await?);
    assert_eq!(bearer(&restarted).await?.as_deref(), Some("second"));
    assert_eq!(store.only_token().as_deref(), Some("refresh-2"));
    restarted.sign_out().await?;
    assert_eq!(store.only_token(), None);
    assert_eq!(bearer(&restarted).await, Err(AuthError::Unauthenticated));

    let started = server.requests("/device");
    let start = started.first().ok_or("device request")?;
    assert_eq!(start.form("audience").as_deref(), Some("rship-api"));
    assert_eq!(start.form("scope").as_deref(), Some("offline_access"));
    assert_eq!(start.form("client_id").as_deref(), Some("rship-link"));
    let tokens = server.requests("/token");
    let [pending, approved, refreshed] = tokens.as_slice() else {
        return Err(format!("expected three token requests, saw {}", tokens.len()).into());
    };
    for request in [pending, approved] {
        assert_eq!(
            request.form("device_code").as_deref(),
            Some("private-device-code")
        );
        assert_eq!(request.form("client_secret"), None);
    }
    assert_eq!(
        refreshed.form("refresh_token").as_deref(),
        Some("refresh-1")
    );
    Ok(())
}

#[tokio::test]
async fn a_device_token_ages_from_the_request_that_issued_it() -> Result {
    let server = FakeAs::start().await?;
    server.script("/device", [device_reply(&server)]);
    // Expires two seconds after it is requested, so it is due for renewal
    // one second in: before the slow response arrives.
    server.script(
        "/token",
        [
            Reply::token("slow", Some("refresh-1"), 2).after(Duration::from_millis(1500)),
            Reply::token("renewed", Some("refresh-2"), 3600),
        ],
    );
    let sign_in = user(
        &server,
        Timeouts::default(),
        Arc::new(MemoryStore::default()),
    )?;
    sign_in.device().await?;
    assert_eq!(bearer(&sign_in).await?.as_deref(), Some("renewed"));
    Ok(())
}

#[tokio::test]
async fn a_second_attempt_is_refused_and_cancel_ends_the_first() -> Result {
    let server = FakeAs::start().await?;
    server.script("/device", [device_reply(&server)]);
    server.script("/token", [Reply::error("authorization_pending")]);
    let sign_in = user(
        &server,
        Timeouts::default(),
        Arc::new(MemoryStore::default()),
    )?;
    let mut phases = sign_in.phases();
    let first = tokio::spawn({
        let sign_in = sign_in.clone();
        async move { sign_in.device().await }
    });
    wait_for(&mut phases, |p| matches!(p, SignInPhase::Waiting { .. })).await?;

    assert_eq!(sign_in.browser(0).await, Err(AuthError::Unavailable));
    assert!(
        matches!(*phases.borrow(), SignInPhase::Waiting { .. }),
        "the refused attempt leaves the running one alone"
    );
    sign_in.cancel();
    assert_eq!(first.await?, Err(AuthError::Unauthenticated));
    assert_eq!(
        *phases.borrow(),
        SignInPhase::Failed(SignInFailure::Cancelled)
    );
    Ok(())
}

#[tokio::test]
async fn dropping_an_attempt_cancels_it_and_frees_the_next() -> Result {
    let server = FakeAs::start().await?;
    server.script("/device", [device_reply(&server)]);
    server.script("/token", [Reply::error("authorization_pending")]);
    let sign_in = user(
        &server,
        Timeouts::default(),
        Arc::new(MemoryStore::default()),
    )?;
    let mut phases = sign_in.phases();
    let abandoned = tokio::time::timeout(Duration::from_millis(300), sign_in.device()).await;
    assert!(abandoned.is_err(), "the attempt was still waiting");
    assert_eq!(
        wait_for(&mut phases, |p| matches!(p, SignInPhase::Failed(_))).await?,
        SignInPhase::Failed(SignInFailure::Cancelled)
    );

    server.script("/device", [device_reply(&server)]);
    server.script("/token", [Reply::token("next", Some("refresh"), 3600)]);
    sign_in.device().await?;
    assert_eq!(bearer(&sign_in).await?.as_deref(), Some("next"));
    Ok(())
}

#[tokio::test]
async fn the_interactive_limit_ends_a_waiting_attempt() -> Result {
    let server = FakeAs::start().await?;
    server.script("/device", [device_reply(&server)]);
    server.script("/token", [Reply::error("authorization_pending")]);
    let timeouts = Timeouts {
        interactive: Duration::from_millis(300),
        ..Timeouts::default()
    };
    let sign_in = user(&server, timeouts, Arc::new(MemoryStore::default()))?;
    assert_eq!(sign_in.device().await, Err(AuthError::Expired));
    assert_eq!(
        *sign_in.phases().borrow(),
        SignInPhase::Failed(SignInFailure::TimedOut)
    );
    Ok(())
}

#[tokio::test]
async fn a_declined_device_sign_in_is_forbidden() -> Result {
    let server = FakeAs::start().await?;
    server.script("/device", [device_reply(&server)]);
    server.script("/token", [Reply::error("access_denied")]);
    let sign_in = user(
        &server,
        Timeouts::default(),
        Arc::new(MemoryStore::default()),
    )?;
    assert_eq!(sign_in.device().await, Err(AuthError::Forbidden));
    assert_eq!(
        *sign_in.phases().borrow(),
        SignInPhase::Failed(SignInFailure::Denied)
    );
    assert_eq!(bearer(&sign_in).await, Err(AuthError::Unauthenticated));
    Ok(())
}

#[tokio::test]
async fn browser_sign_in_redeems_the_loopback_callback_with_pkce() -> Result {
    let server = FakeAs::start().await?;
    server.script("/token", [Reply::token("browser", Some("refresh"), 3600)]);
    let sign_in = user(
        &server,
        Timeouts::default(),
        Arc::new(MemoryStore::default()),
    )?;
    let mut phases = sign_in.phases();
    let attempt = tokio::spawn({
        let sign_in = sign_in.clone();
        async move { sign_in.browser(0).await }
    });
    let SignInPhase::Waiting {
        verification_url,
        user_code: None,
        ..
    } = wait_for(&mut phases, |p| matches!(p, SignInPhase::Waiting { .. })).await?
    else {
        return Err("browser sign-in shows no user code".into());
    };
    let authorize = url::Url::parse(&verification_url)?;
    assert_eq!(
        authorize.as_str().split('?').next(),
        Some(format!("{}authorize", server.issuer).as_str())
    );
    let query = |name: &str| {
        authorize
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    assert_eq!(query("audience").as_deref(), Some("rship-api"));
    assert_eq!(query("code_challenge_method").as_deref(), Some("S256"));
    let redirect = query("redirect_uri").ok_or("redirect_uri")?;
    let state = query("state").ok_or("state")?;

    let http = reqwest::Client::new();
    let forged = http
        .get(format!("{redirect}?code=stolen&state=wrong"))
        .send()
        .await?;
    assert_eq!(forged.status(), 400);
    let callback = http
        .get(format!("{redirect}?code=auth-code&state={state}"))
        .send()
        .await?;
    assert_eq!(callback.status(), 200);
    attempt.await??;
    assert_eq!(bearer(&sign_in).await?.as_deref(), Some("browser"));
    assert_eq!(
        *phases.borrow(),
        SignInPhase::Complete { persisted: false },
        "a memory store does not persist"
    );

    let tokens = server.requests("/token");
    let exchange = tokens.first().ok_or("token request")?;
    assert_eq!(exchange.form("code").as_deref(), Some("auth-code"));
    assert_eq!(exchange.form("redirect_uri"), Some(redirect));
    assert!(exchange.form("code_verifier").is_some());
    assert_eq!(exchange.form("client_secret"), None);
    Ok(())
}

#[tokio::test]
async fn concurrent_callers_share_one_refresh() -> Result {
    let server = FakeAs::start().await?;
    let store = Arc::new(DiskStore::default());
    signed_in(&server, store.clone()).await?;
    let fresh = user(&server, Timeouts::default(), store)?;
    assert!(fresh.restore().await?);
    server.script(
        "/token",
        [Reply::token("refreshed", Some("refresh-2"), 3600).after(Duration::from_millis(200))],
    );
    let before = server.requests("/token").len();
    let (a, b, c) = tokio::join!(bearer(&fresh), bearer(&fresh), bearer(&fresh));
    for token in [a?, b?, c?] {
        assert_eq!(token.as_deref(), Some("refreshed"));
    }
    assert_eq!(server.requests("/token").len(), before.saturating_add(1));
    Ok(())
}

#[tokio::test]
async fn sign_ins_with_different_scopes_never_share_a_saved_token() -> Result {
    let server = FakeAs::start().await?;
    let store = Arc::new(DiskStore::default());
    let provider = Provider::new(&server.issuer, Timeouts::default())?
        .with_target(TargetResource::Audience("rship-api".into()));
    let with_scopes = |scopes: &[&str]| {
        provider.user(
            PublicClient {
                scopes: scopes.iter().map(|&scope| scope.to_owned()).collect(),
                ..PublicClient::new("rship-link")
            },
            store.clone(),
        )
    };
    server.script("/device", [device_reply(&server)]);
    server.script("/token", [Reply::token("first", Some("refresh-1"), 3600)]);
    with_scopes(&["read write"])?.device().await?;
    assert!(
        !with_scopes(&["read", "write"])?.restore().await?,
        "one scope containing a space is not two scopes"
    );
    assert!(with_scopes(&["read write"])?.restore().await?);
    Ok(())
}

#[tokio::test]
async fn a_refresh_its_caller_abandons_still_keeps_the_rotated_token() -> Result {
    let server = FakeAs::start().await?;
    let store = Arc::new(DiskStore::default());
    signed_in(&server, store.clone()).await?;
    let restarted = user(&server, Timeouts::default(), store.clone())?;
    assert!(restarted.restore().await?);
    server.script(
        "/token",
        [Reply::token("refreshed", Some("refresh-2"), 3600).after(Duration::from_millis(300))],
    );
    let abandoned = tokio::time::timeout(Duration::from_millis(50), bearer(&restarted)).await;
    assert!(abandoned.is_err(), "the caller gave up mid-refresh");
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.only_token().as_deref() != Some("refresh-2") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "the rotated refresh token was never saved")?;
    let before = server.requests("/token").len();
    assert_eq!(bearer(&restarted).await?.as_deref(), Some("refreshed"));
    assert_eq!(server.requests("/token").len(), before);
    Ok(())
}

#[tokio::test]
async fn a_revoked_refresh_token_signs_the_user_out() -> Result {
    let server = FakeAs::start().await?;
    let store = Arc::new(DiskStore::default());
    signed_in(&server, store.clone()).await?;
    let restarted = user(&server, Timeouts::default(), store.clone())?;
    assert!(restarted.restore().await?);
    server.script("/token", [Reply::error("invalid_grant")]);
    assert_eq!(bearer(&restarted).await, Err(AuthError::Revoked));
    assert_eq!(store.only_token(), None);
    assert_eq!(bearer(&restarted).await, Err(AuthError::Unauthenticated));
    Ok(())
}

#[tokio::test]
async fn a_revoked_session_is_reported_even_when_the_store_cannot_forget_it() -> Result {
    let server = FakeAs::start().await?;
    let store = Arc::new(DiskStore::default());
    signed_in(&server, store.clone()).await?;
    let restarted = user(&server, Timeouts::default(), store.clone())?;
    assert!(restarted.restore().await?);
    store.unclearable.store(true, Ordering::Release);
    server.script("/token", [Reply::error("invalid_grant")]);
    assert_eq!(bearer(&restarted).await, Err(AuthError::Revoked));
    assert_eq!(bearer(&restarted).await, Err(AuthError::Unauthenticated));
    Ok(())
}

#[tokio::test]
async fn a_rotated_token_the_store_cannot_save_replaces_the_stale_one_with_nothing() -> Result {
    let server = FakeAs::start().await?;
    let store = Arc::new(DiskStore::default());
    signed_in(&server, store.clone()).await?;
    let restarted = user(&server, Timeouts::default(), store.clone())?;
    assert!(restarted.restore().await?);
    assert!(restarted.is_persistent());
    store.broken.store(true, Ordering::Release);
    server.script(
        "/token",
        [Reply::token("refreshed", Some("refresh-2"), 3600)],
    );
    assert_eq!(bearer(&restarted).await?.as_deref(), Some("refreshed"));
    assert_eq!(
        store.only_token(),
        None,
        "the spent refresh token is not left to fail the next run"
    );
    assert!(!restarted.is_persistent());
    Ok(())
}

#[tokio::test]
async fn a_sign_in_the_store_cannot_save_is_reported_as_not_persisted() -> Result {
    let server = FakeAs::start().await?;
    let store = Arc::new(DiskStore::default());
    store.broken.store(true, Ordering::Release);
    let sign_in = signed_in(&server, store).await?;
    assert_eq!(
        *sign_in.phases().borrow(),
        SignInPhase::Complete { persisted: false }
    );
    assert!(!sign_in.is_persistent());
    assert_eq!(bearer(&sign_in).await?.as_deref(), Some("first"));
    Ok(())
}

#[test]
fn bearer_tokens_travel_only_over_secure_transports() {
    for url in [
        "wss://rship.example/myko",
        "https://rship.example/",
        "ws://127.0.0.1:5155/",
        "ws://localhost:5155/",
    ] {
        assert_eq!(secure_transport(url), Ok(()), "{url}");
    }
    for url in [
        "ws://rship.example/",
        "http://rship.example/",
        "wss://user:pw@rship.example/",
        "ftp://rship.example/",
    ] {
        assert_eq!(secure_transport(url), Err(AuthError::Unavailable), "{url}");
    }
}
