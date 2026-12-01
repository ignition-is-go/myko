#![cfg(all(feature = "client", not(target_arch = "wasm32")))]
#![allow(clippy::panic_in_result_fn)]

mod support;

use base64::Engine as _;
use myko_auth::{
    AuthError, CredentialProvider, Timeouts,
    client::{ClientAuth, ClientCredentials, Provider, Secret, ServiceAccount, TargetResource},
};
use support::{FakeAs, Reply, Result};

fn account() -> Result<ServiceAccount> {
    Ok(ServiceAccount::new(
        "machine-1",
        Secret::new("fixture-secret"),
    )?)
}

async fn bearer(credentials: &ClientCredentials) -> std::result::Result<Option<String>, AuthError> {
    Ok(credentials.credentials().await?.bearer)
}

#[tokio::test]
async fn discovered_token_endpoint_uses_basic_auth_and_resource_indicator() -> Result {
    let server = FakeAs::start().await?;
    server.script("/token", [Reply::token("machine-token", None, 3600)]);
    let provider = Provider::new(&server.issuer, Timeouts::default())?
        .with_target(TargetResource::Resource("https://api.example/".into()));
    let credentials = provider
        .client_credentials(account()?)
        .with_scope("read:cameras write:cameras");

    assert_eq!(
        bearer(&credentials).await?.as_deref(),
        Some("machine-token")
    );
    assert_eq!(
        bearer(&credentials.clone()).await?.as_deref(),
        Some("machine-token"),
        "a clone reuses the cached token"
    );

    let requests = server.requests("/token");
    let [request] = requests.as_slice() else {
        return Err(format!("expected one token request, saw {}", requests.len()).into());
    };
    let basic = base64::engine::general_purpose::STANDARD.encode("machine-1:fixture-secret");
    assert_eq!(
        request.header("authorization"),
        Some(format!("Basic {basic}").as_str())
    );
    assert_eq!(
        request.form("grant_type").as_deref(),
        Some("client_credentials")
    );
    assert_eq!(
        request.form("resource").as_deref(),
        Some("https://api.example/")
    );
    assert_eq!(
        request.form("scope").as_deref(),
        Some("read:cameras write:cameras")
    );
    assert_eq!(request.form("client_secret"), None);
    Ok(())
}

#[tokio::test]
async fn audience_target_with_post_auth_sends_the_secret_in_the_body() -> Result {
    let server = FakeAs::start().await?;
    server.script("/token", [Reply::token("machine-token", None, 3600)]);
    let credentials = Provider::new(&server.issuer, Timeouts::default())?
        .with_target(TargetResource::Audience("myko-api".into()))
        .client_credentials(account()?)
        .with_client_auth(ClientAuth::Post);

    assert_eq!(
        bearer(&credentials).await?.as_deref(),
        Some("machine-token")
    );
    let requests = server.requests("/token");
    let request = requests.first().ok_or("token request")?;
    assert_eq!(request.header("authorization"), None);
    assert_eq!(request.form("client_id").as_deref(), Some("machine-1"));
    assert_eq!(
        request.form("client_secret").as_deref(),
        Some("fixture-secret")
    );
    assert_eq!(request.form("audience").as_deref(), Some("myko-api"));
    assert_eq!(request.form("resource"), None);
    Ok(())
}

#[tokio::test]
async fn flows_from_one_provider_share_one_discovery() -> Result {
    let server = FakeAs::start().await?;
    server.script(
        "/token",
        [
            Reply::token("first", None, 3600),
            Reply::token("second", None, 3600),
        ],
    );
    let provider = Provider::new(&server.issuer, Timeouts::default())?;
    let first = provider.client_credentials(account()?);
    let second = provider.client_credentials(account()?).with_scope("read");
    assert_eq!(bearer(&first).await?.as_deref(), Some("first"));
    assert_eq!(bearer(&second).await?.as_deref(), Some("second"));
    assert_eq!(
        server.requests("/.well-known/openid-configuration").len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn concurrent_callers_share_one_token_request() -> Result {
    let server = FakeAs::start().await?;
    server.script(
        "/token",
        [Reply::token("only", None, 3600).after(std::time::Duration::from_millis(200))],
    );
    let credentials =
        Provider::new(&server.issuer, Timeouts::default())?.client_credentials(account()?);
    let (a, b, c) = tokio::join!(
        bearer(&credentials),
        bearer(&credentials),
        bearer(&credentials)
    );
    for token in [a?, b?, c?] {
        assert_eq!(token.as_deref(), Some("only"));
    }
    assert_eq!(server.requests("/token").len(), 1);
    Ok(())
}

#[tokio::test]
async fn tokens_inside_renewal_margin_are_replaced() -> Result {
    let server = FakeAs::start().await?;
    server.script(
        "/token",
        [
            Reply::token("first", None, 1),
            Reply::token("second", None, 1),
        ],
    );
    let credentials =
        Provider::new(&server.issuer, Timeouts::default())?.client_credentials(account()?);
    assert_eq!(bearer(&credentials).await?.as_deref(), Some("first"));
    assert_eq!(bearer(&credentials).await?.as_deref(), Some("second"));
    Ok(())
}

#[tokio::test]
async fn unusable_token_responses_are_rejected() -> Result {
    for reply in [
        Reply::token("t", None, 0),
        Reply::json(&serde_json::json!({
            "access_token": "t", "token_type": "mac", "expires_in": 3600,
        })),
        Reply::token("", None, 3600),
        Reply::error("invalid_client"),
    ] {
        let server = FakeAs::start().await?;
        server.script("/token", [reply]);
        let credentials =
            Provider::new(&server.issuer, Timeouts::default())?.client_credentials(account()?);
        assert_eq!(bearer(&credentials).await, Err(AuthError::Unavailable));
    }
    Ok(())
}

#[tokio::test]
async fn a_discovery_document_for_another_issuer_is_rejected() -> Result {
    let server = FakeAs::start().await?;
    server.script("/token", [Reply::token("t", None, 3600)]);
    // The issuer must match discovery exactly; the slash is part of it.
    let issuer = server.issuer.trim_end_matches('/');
    let credentials = Provider::new(issuer, Timeouts::default())?.client_credentials(account()?);
    assert_eq!(bearer(&credentials).await, Err(AuthError::Unavailable));
    assert!(server.requests("/token").is_empty());
    Ok(())
}

#[test]
fn insecure_issuers_are_rejected() {
    for issuer in [
        "http://auth.example/",
        "https://user:pw@auth.example/",
        "https://auth.example/?tenant=a",
        "https://auth.example/#top",
        "not a url",
    ] {
        assert!(
            Provider::new(issuer, Timeouts::default()).is_err(),
            "{issuer} accepted"
        );
    }
    for issuer in [
        "https://auth.example/",
        "http://127.0.0.1:9/",
        "http://localhost:9/",
    ] {
        assert!(
            Provider::new(issuer, Timeouts::default()).is_ok(),
            "{issuer} rejected"
        );
    }
}

#[tokio::test]
async fn reconfigured_clones_do_not_share_tokens() -> Result {
    let server = FakeAs::start().await?;
    server.script(
        "/token",
        ["original", "scoped", "targeted", "post"].map(|t| Reply::token(t, None, 3600)),
    );
    let credentials =
        Provider::new(&server.issuer, Timeouts::default())?.client_credentials(account()?);
    assert_eq!(bearer(&credentials).await?.as_deref(), Some("original"));
    let scoped = credentials.clone().with_scope("read");
    assert_eq!(bearer(&scoped).await?.as_deref(), Some("scoped"));
    let targeted = credentials
        .clone()
        .with_target(TargetResource::Audience("other-api".into()));
    assert_eq!(bearer(&targeted).await?.as_deref(), Some("targeted"));
    let post = credentials.clone().with_client_auth(ClientAuth::Post);
    assert_eq!(bearer(&post).await?.as_deref(), Some("post"));
    assert_eq!(bearer(&credentials).await?.as_deref(), Some("original"));
    let requests = server.requests("/token");
    assert_eq!(requests.len(), 4);
    let form =
        |index: usize, name: &str| requests.get(index).and_then(|request| request.form(name));
    assert_eq!(form(1, "scope").as_deref(), Some("read"));
    assert_eq!(form(2, "audience").as_deref(), Some("other-api"));
    assert_eq!(form(3, "client_secret").as_deref(), Some("fixture-secret"));
    Ok(())
}

/// A Myko server's RFC 9728 metadata naming `resource` and `issuers`.
fn resource_metadata(resource: &str, issuers: &[&str]) -> Reply {
    Reply::json(&serde_json::json!({
        "resource": resource,
        "authorization_servers": issuers,
    }))
}

#[tokio::test]
async fn a_server_url_is_enough_to_request_tokens_for_its_api() -> Result {
    let authority = FakeAs::start().await?;
    let server = FakeAs::start().await?;
    let api = server.issuer.trim_end_matches('/').to_owned();
    server.script(
        "/.well-known/oauth-protected-resource",
        [resource_metadata(&api, &[&authority.issuer])],
    );
    authority.script("/token", [Reply::token("machine-token", None, 3600)]);
    let provider = Provider::for_resource(
        &format!("{}myko", server.issuer.replace("http://", "ws://")),
        &authority.issuer,
        Timeouts::default(),
    )
    .await?;
    assert_eq!(provider.target(), &TargetResource::Resource(api.clone()));
    let credentials = provider.client_credentials(account()?);
    assert_eq!(
        bearer(&credentials).await?.as_deref(),
        Some("machine-token")
    );
    let requests = authority.requests("/token");
    assert_eq!(requests.first().and_then(|r| r.form("resource")), Some(api));
    assert_eq!(
        server
            .requests("/.well-known/oauth-protected-resource/myko")
            .len(),
        1,
        "the path-specific metadata is tried first"
    );
    Ok(())
}

#[tokio::test]
async fn a_server_cannot_point_a_client_secret_at_another_issuer_or_api() -> Result {
    let authority = FakeAs::start().await?;
    let server = FakeAs::start().await?;
    let api = server.issuer.trim_end_matches('/').to_owned();
    let hostile = FakeAs::start().await?;
    for metadata in [
        resource_metadata(&api, &[&hostile.issuer]),
        resource_metadata(&api, &[authority.issuer.trim_end_matches('/')]),
        resource_metadata("https://api.example", &[&authority.issuer]),
    ] {
        server.script("/.well-known/oauth-protected-resource", [metadata]);
        assert_eq!(
            Provider::for_resource(&server.issuer, &authority.issuer, Timeouts::default())
                .await
                .err(),
            Some(AuthError::Unavailable)
        );
    }
    assert!(authority.requests("/token").is_empty());
    assert!(hostile.requests("/token").is_empty());
    Ok(())
}
