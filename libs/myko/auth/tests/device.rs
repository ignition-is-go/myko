#![cfg(all(feature = "client", not(target_arch = "wasm32")))]
#![allow(clippy::panic_in_result_fn)]

mod support;

use std::sync::{Arc, Mutex};

use myko_auth::{
    AuthError, CredentialProvider,
    client::{DeviceCode, DeviceCodeConfig, DeviceTokenStore, TargetResource},
};
use serde_json::json;
use support::{FakeAs, Reply, Result};

#[derive(Default)]
struct Store(Mutex<Option<String>>);

impl DeviceTokenStore for Store {
    fn load(&self) -> std::result::Result<Option<String>, AuthError> {
        self.0
            .lock()
            .map(|token| token.clone())
            .map_err(|_| AuthError::Unavailable)
    }

    fn save(&self, token: Option<&str>) -> std::result::Result<(), AuthError> {
        *self.0.lock().map_err(|_| AuthError::Unavailable)? = token.map(str::to_owned);
        Ok(())
    }
}

#[tokio::test]
async fn device_login_shows_code_and_refreshes_after_restart() -> Result {
    let server = FakeAs::start().await?;
    server.script(
        "/device",
        [Reply::json(&json!({
            "device_code": "private-device-code",
            "user_code": "LINK-123",
            "verification_uri": format!("{}activate", server.issuer),
            "expires_in": 60,
            "interval": 1,
        }))],
    );
    server.script(
        "/token",
        [
            Reply::error("authorization_pending"),
            Reply::token("first", Some("refresh-1"), 3600),
            Reply::token("second", Some("refresh-2"), 3600),
        ],
    );
    let settings = || DeviceCodeConfig {
        client_id: "rship-link".into(),
        device_authorization_url: format!("{}device", server.issuer),
        token_url: format!("{}token", server.issuer),
        target: TargetResource::Audience("rship-api".into()),
        scopes: vec!["offline_access".into()],
    };
    let store = Arc::new(Store::default());
    let provider = DeviceCode::new(settings(), Some(store.clone()))?;
    assert!(matches!(
        provider.credentials().await,
        Err(AuthError::Unauthenticated)
    ));
    let mut prompt = None;
    provider.sign_in(|value| prompt = Some(value)).await?;
    let prompt = prompt.ok_or("missing device prompt")?;
    assert_eq!(prompt.user_code, "LINK-123");
    assert_eq!(
        provider.credentials().await?.bearer.as_deref(),
        Some("first")
    );
    let restarted = DeviceCode::new(settings(), Some(store.clone()))?;
    assert_eq!(
        restarted.credentials().await?.bearer.as_deref(),
        Some("second")
    );
    assert_eq!(store.load()?.as_deref(), Some("refresh-2"));
    restarted.sign_out().await?;
    assert_eq!(store.load()?, None);
    Ok(())
}
