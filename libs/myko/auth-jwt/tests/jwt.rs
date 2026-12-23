#![allow(clippy::panic_in_result_fn)]

#[path = "../../auth-client/tests/support/mod.rs"]
mod support;

use std::time::{SystemTime, UNIX_EPOCH};

use jsonwebtoken::{Algorithm, EncodingKey, Header, encode, jwk::JwkSet};
use myko_auth::{
    AuthError, Authenticator, CredentialProvider, Credentials, PrincipalKind, Timeouts,
};
use myko_auth_client::{Provider, Secret, ServiceAccount, TargetResource};
use myko_auth_jwt::JwtAuthenticator;
use serde_json::{Value, json};
use support::{FakeAs, Reply, Result, set, sign};

async fn authenticate(
    verifier: &impl Authenticator,
    token: String,
) -> std::result::Result<myko_auth::AuthenticatedIdentity, AuthError> {
    verifier
        .authenticate(Credentials {
            bearer: Some(token),
        })
        .await
}

const JWKS: &str = include_str!("../../auth-client/tests/fixtures/jwks.json");
const PRIVATE_KEY: &[u8] = include_bytes!("../../auth-client/tests/fixtures/test-key.pem");

/// A verifier for `myko-api` that fetches its keys from `server` on demand.
fn downloading(server: &FakeAs) -> Result<JwtAuthenticator> {
    Ok(JwtAuthenticator::with_jwks_uri(
        &server.issuer,
        "myko-api",
        &format!("{}jwks", server.issuer),
        Timeouts::default(),
    )?)
}

/// A verifier for `myko-api` that already holds `server`'s keys.
fn seeded(server: &FakeAs) -> Result<JwtAuthenticator> {
    Ok(downloading(server)?.with_keys(serde_json::from_str::<JwkSet>(JWKS)?)?)
}

/// Like [`sign`], with a chosen algorithm and key ID.
fn sign_as(claims: &Value, algorithm: Algorithm, kid: Option<&str>) -> Result<String> {
    let mut header = Header::new(algorithm);
    header.kid = kid.map(str::to_owned);
    Ok(encode(
        &header,
        claims,
        &EncodingKey::from_rsa_pem(PRIVATE_KEY)?,
    )?)
}

fn without(claims: &Value, key: &str) -> Value {
    let mut claims = claims.clone();
    if let Some(object) = claims.as_object_mut() {
        object.remove(key);
    }
    claims
}

fn with(claims: &Value, key: &str, value: Value) -> Value {
    let mut claims = claims.clone();
    set(&mut claims, key, value);
    claims
}

#[tokio::test]
async fn a_service_token_from_the_provider_verifies_as_that_service() -> Result {
    let server = FakeAs::start().await?;
    let mut claims = server.claims("myko-api", "machine-1")?;
    set(&mut claims, "azp", json!("machine-1"));
    set(&mut claims, "scope", json!("Camera:read"));
    server.script("/token", [Reply::token(&sign(&claims)?, None, 300)]);
    let provider = Provider::new(&server.issuer, Timeouts::default())?
        .with_target(TargetResource::Audience("myko-api".into()));
    let token = provider
        .client_credentials(ServiceAccount::new("machine-1", Secret::new("s"))?)
        .credentials()
        .await?
        .bearer
        .ok_or("bearer")?;

    let identity = authenticate(&JwtAuthenticator::for_provider(&provider)?, token).await?;
    assert_eq!(identity.principal.issuer, server.issuer);
    assert_eq!(identity.principal.subject, "machine-1");
    assert_eq!(identity.principal.kind, PrincipalKind::Service);
    assert_eq!(identity.client_id.as_deref(), Some("machine-1"));
    assert_eq!(identity.scopes, ["Camera:read"]);
    assert_eq!(
        server.requests("/.well-known/openid-configuration").len(),
        1,
        "the verifier reused the client's discovery"
    );
    Ok(())
}

#[tokio::test]
async fn service_principals_are_recognised_by_rfc_9068_and_auth0_conventions() -> Result {
    let server = FakeAs::start().await?;
    let verifier = JwtAuthenticator::for_provider(
        &Provider::new(&server.issuer, Timeouts::default())?
            .with_target(TargetResource::Resource("myko-api".into())),
    )?;
    let cases = [
        (json!({"sub": "svc", "azp": "svc"}), PrincipalKind::Service),
        (
            json!({"sub": "svc", "client_id": "svc"}),
            PrincipalKind::Service,
        ),
        (
            json!({"sub": "svc@clients", "azp": "svc"}),
            PrincipalKind::Service,
        ),
        (
            json!({"sub": "x", "gty": "client-credentials"}),
            PrincipalKind::Service,
        ),
        (
            json!({"sub": "auth0|user", "azp": "app"}),
            PrincipalKind::User,
        ),
        (
            json!({"sub": "other@clients", "azp": "app"}),
            PrincipalKind::User,
        ),
        (json!({"sub": "svc"}), PrincipalKind::User),
    ];
    for (extra, kind) in cases {
        let mut claims = server.claims("myko-api", "")?;
        for (key, value) in extra.as_object().ok_or("object")? {
            set(&mut claims, key, value.clone());
        }
        let identity = authenticate(&verifier, sign(&claims)?).await?;
        assert_eq!(identity.principal.kind, kind, "{extra}");
    }
    Ok(())
}

#[tokio::test]
async fn tokens_for_another_audience_or_issuer_are_rejected() -> Result {
    let server = FakeAs::start().await?;
    let verifier = JwtAuthenticator::for_provider(
        &Provider::new(&server.issuer, Timeouts::default())?
            .with_target(TargetResource::Audience("myko-api".into())),
    )?;
    let other_audience = server.claims("other-api", "user")?;
    let mut other_issuer = server.claims("myko-api", "user")?;
    set(
        &mut other_issuer,
        "iss",
        json!(server.issuer.trim_end_matches('/')),
    );
    for claims in [other_audience, other_issuer] {
        assert_eq!(
            authenticate(&verifier, sign(&claims)?).await.err(),
            Some(AuthError::Unauthenticated)
        );
    }
    let accepted = verifier.for_audience("other-api")?;
    authenticate(&accepted, sign(&server.claims("other-api", "user")?)?).await?;
    Ok(())
}

#[tokio::test]
async fn a_token_for_any_accepted_audience_verifies_and_others_are_rejected() -> Result {
    let server = FakeAs::start().await?;
    let verifier = JwtAuthenticator::for_provider(
        &Provider::new(&server.issuer, Timeouts::default())?
            .with_target(TargetResource::Audience("myko-api".into())),
    )?;
    let accepted = [
        "https://api.group.example".to_owned(),
        "https://mcp.group.example".to_owned(),
    ];
    for audience in &accepted {
        let identity = verifier
            .authenticate_for_any(
                Credentials {
                    bearer: Some(sign(&server.claims(audience, "user")?)?),
                },
                &accepted,
            )
            .await?;
        assert_eq!(identity.principal.subject, "user");
    }
    let outsider = verifier
        .authenticate_for_any(
            Credentials {
                bearer: Some(sign(&server.claims("https://api.other.example", "user")?)?),
            },
            &accepted,
        )
        .await;
    assert_eq!(outsider.err(), Some(AuthError::Unauthenticated));
    Ok(())
}

#[test]
fn a_verifier_needs_a_target_api() -> Result {
    let provider = Provider::new("https://issuer.example/", Timeouts::default())?;
    assert!(matches!(
        JwtAuthenticator::for_provider(&provider),
        Err(AuthError::Unavailable)
    ));
    Ok(())
}

#[tokio::test]
async fn expired_and_future_tokens_are_rejected() -> Result {
    let server = FakeAs::start().await?;
    let verifier = seeded(&server)?;
    let claims = server.claims("myko-api", "user")?;
    authenticate(&verifier, sign(&claims)?).await?;
    assert_eq!(
        authenticate(&verifier, sign(&with(&claims, "exp", json!(1)))?)
            .await
            .err(),
        Some(AuthError::Expired)
    );
    let in_an_hour = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .saturating_add(3600);
    assert_eq!(
        authenticate(&verifier, sign(&with(&claims, "nbf", json!(in_an_hour)))?)
            .await
            .err(),
        Some(AuthError::Unauthenticated)
    );
    Ok(())
}

#[tokio::test]
async fn missing_required_claims_and_empty_subjects_are_rejected() -> Result {
    let server = FakeAs::start().await?;
    let verifier = seeded(&server)?;
    let claims = server.claims("myko-api", "user")?;
    for field in ["iss", "aud", "sub", "exp"] {
        assert_eq!(
            authenticate(&verifier, sign(&without(&claims, field))?)
                .await
                .err(),
            Some(AuthError::Unauthenticated),
            "without {field}"
        );
    }
    for subject in ["", "  "] {
        assert_eq!(
            authenticate(&verifier, sign(&with(&claims, "sub", json!(subject)))?)
                .await
                .err(),
            Some(AuthError::Unauthenticated),
            "subject {subject:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn unknown_or_missing_keys_and_altered_signatures_are_rejected() -> Result {
    let server = FakeAs::start().await?;
    let verifier = seeded(&server)?;
    let claims = server.claims("myko-api", "user")?;
    for kid in [None, Some(""), Some("unknown-key")] {
        assert_eq!(
            authenticate(&verifier, sign_as(&claims, Algorithm::RS256, kid)?)
                .await
                .err(),
            Some(AuthError::Unauthenticated),
            "kid {kid:?}"
        );
    }
    let genuine = sign(&claims)?;
    let (_, signature) = genuine.rsplit_once('.').ok_or("signature")?;
    let forged = sign(&with(&claims, "sub", json!("admin")))?;
    let (altered, _) = forged.rsplit_once('.').ok_or("signature")?;
    assert_eq!(
        authenticate(&verifier, format!("{altered}.{signature}"))
            .await
            .err(),
        Some(AuthError::Unauthenticated)
    );
    Ok(())
}

#[tokio::test]
async fn only_rs256_tokens_are_accepted() -> Result {
    let server = FakeAs::start().await?;
    let verifier = seeded(&server)?;
    let claims = server.claims("myko-api", "user")?;
    let keys: Value = serde_json::from_str(JWKS)?;
    let modulus = keys
        .pointer("/keys/0/n")
        .and_then(Value::as_str)
        .ok_or("modulus")?;
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some("fixture-key".into());
    let public_key_as_secret = encode(
        &header,
        &claims,
        &EncodingKey::from_secret(modulus.as_bytes()),
    )?;
    assert_eq!(
        authenticate(&verifier, public_key_as_secret).await.err(),
        Some(AuthError::Unauthenticated),
        "an HMAC over the public key"
    );
    let other_rsa = sign_as(&claims, Algorithm::RS512, Some("fixture-key"))?;
    assert_eq!(
        authenticate(&verifier, other_rsa).await.err(),
        Some(AuthError::Unauthenticated),
        "the genuine key with another algorithm"
    );
    Ok(())
}

#[tokio::test]
async fn downloaded_keys_are_cached_and_unknown_keys_cannot_force_repeated_fetches() -> Result {
    let server = FakeAs::start().await?;
    let verifier = downloading(&server)?;
    let claims = server.claims("myko-api", "user")?;
    for _ in 0..2 {
        let identity = authenticate(&verifier, sign(&claims)?).await?;
        assert_eq!(identity.principal.subject, "user");
    }
    assert_eq!(server.requests("/jwks").len(), 1, "the keys are cached");
    for kid in ["unknown-a", "unknown-b"] {
        assert_eq!(
            authenticate(&verifier, sign_as(&claims, Algorithm::RS256, Some(kid))?)
                .await
                .err(),
            Some(AuthError::Unauthenticated)
        );
    }
    assert_eq!(
        server.requests("/jwks").len(),
        1,
        "unknown keys wait for the refresh cooldown"
    );
    Ok(())
}

#[tokio::test]
async fn tokens_for_an_api_can_have_multiple_audiences() -> Result {
    let server = FakeAs::start().await?;
    let mut claims = server.claims("myko-api", "user")?;
    set(
        &mut claims,
        "aud",
        json!([format!("{}userinfo", server.issuer), "myko-api"]),
    );
    let identity = authenticate(&seeded(&server)?, sign(&claims)?).await?;
    assert_eq!(identity.principal.subject, "user");
    Ok(())
}

#[tokio::test]
async fn id_tokens_bind_nonce_and_authorized_party_to_the_browser_client() -> Result {
    let server = FakeAs::start().await?;
    let verifier = seeded(&server)?.for_audience("browser-client")?;
    let mut shared = server.claims("browser-client", "user")?;
    set(&mut shared, "nonce", json!("expected"));
    let own = shared.clone();
    set(
        &mut shared,
        "aud",
        json!(["browser-client", "another-resource"]),
    );
    let shared = with(&shared, "azp", json!("browser-client"));

    verifier
        .verify_id_token(&sign(&own)?, Some("expected"))
        .await?;
    let accepted = sign(&shared)?;
    verifier
        .verify_id_token(&accepted, Some("expected"))
        .await?;
    assert_eq!(
        verifier
            .verify_id_token(&accepted, Some("other"))
            .await
            .err(),
        Some(AuthError::Unauthenticated),
        "another login's nonce"
    );
    for (rejected, why) in [
        (
            without(&shared, "azp"),
            "several audiences, no authorized party",
        ),
        (
            with(&shared, "azp", json!("another-client")),
            "several audiences, another authorized party",
        ),
        (
            with(&own, "azp", json!("another-client")),
            "one audience, another authorized party",
        ),
    ] {
        assert_eq!(
            verifier
                .verify_id_token(&sign(&rejected)?, Some("expected"))
                .await
                .err(),
            Some(AuthError::Unauthenticated),
            "{why}"
        );
    }
    Ok(())
}

#[test]
fn unsafe_endpoints_and_empty_audiences_are_rejected() {
    let build = |issuer: &str, audience: &str, jwks: &str| {
        JwtAuthenticator::with_jwks_uri(issuer, audience, jwks, Timeouts::default())
    };
    let issuer = "https://tenant.example/";
    assert!(build(issuer, "myko-api", "https://tenant.example/jwks").is_ok());
    for url in [
        "http://tenant.example/",
        "https://secret@tenant.example/",
        "https://tenant.example/?query=secret",
        "https://tenant.example/#fragment",
    ] {
        assert!(build(url, "myko-api", issuer).is_err(), "issuer {url}");
        assert!(
            build(issuer, "myko-api", url).is_err(),
            "key endpoint {url}"
        );
    }
    assert!(build(issuer, " ", issuer).is_err(), "empty audience");
}
