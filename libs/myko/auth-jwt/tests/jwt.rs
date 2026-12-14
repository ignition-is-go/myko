#![allow(clippy::panic_in_result_fn)]

#[path = "../../auth-client/tests/support/mod.rs"]
mod support;

use myko_auth::{
    AuthError, Authenticator, CredentialProvider, Credentials, PrincipalKind, Timeouts,
};
use myko_auth_client::{Provider, Secret, ServiceAccount, TargetResource};
use myko_auth_jwt::JwtAuthenticator;
use serde_json::json;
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
