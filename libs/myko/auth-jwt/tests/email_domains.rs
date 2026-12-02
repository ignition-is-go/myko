#![allow(clippy::panic_in_result_fn)]

#[path = "../../auth-client/tests/support/mod.rs"]
mod support;

use myko_auth::{
    AuthError, AuthenticatedIdentity, Authenticator, Credentials, PrincipalKind, Timeouts,
};
use myko_auth_client::{Provider, TargetResource};
use myko_auth_jwt::{EmailDomains, EmailDomainsError, JwtAuthenticator};
use serde_json::{Value, json};
use support::{FakeAs, Reply, Result, set, sign};

const API: &str = "https://api.example";

async fn authenticate(
    verifier: &JwtAuthenticator,
    token: &str,
) -> std::result::Result<AuthenticatedIdentity, AuthError> {
    verifier
        .authenticate(Credentials {
            bearer: Some(token.to_owned()),
        })
        .await
}

fn verifier(server: &FakeAs, domains: &[&str]) -> Result<JwtAuthenticator> {
    Ok(JwtAuthenticator::for_provider(
        &Provider::new(&server.issuer, Timeouts::default())?
            .with_target(TargetResource::Audience(API.into())),
    )?
    .with_email_domains(EmailDomains::new(domains)?))
}

fn user_token(server: &FakeAs, subject: &str) -> Result<String> {
    let mut claims = server.claims(API, subject)?;
    set(&mut claims, "azp", json!("native-app"));
    sign(&claims)
}

fn user_info(subject: &str, email: &str, verified: &Value) -> Reply {
    Reply::json(&json!({ "sub": subject, "email": email, "email_verified": verified }))
}

#[tokio::test]
async fn a_verified_user_in_a_listed_domain_is_admitted_with_one_userinfo_call() -> Result {
    let server = FakeAs::start().await?;
    let verifier = verifier(&server, &["Example.com", "partners.example"])?;
    let token = user_token(&server, "user-1")?;
    server.script(
        "/userinfo",
        [user_info("user-1", "Person@EXAMPLE.com", &json!(true))],
    );

    let identity = authenticate(&verifier, &token).await?;
    assert_eq!(identity.principal.subject, "user-1");
    assert_eq!(identity.principal.kind, PrincipalKind::User);
    let again = verifier.for_audience(API)?.verify_user(&token).await?;
    assert_eq!(
        again.user_info.get("email"),
        Some(&json!("Person@EXAMPLE.com"))
    );

    let calls = server.requests("/userinfo");
    assert_eq!(calls.len(), 1, "the answer is kept until the token expires");
    assert_eq!(
        calls.first().and_then(|call| call.header("authorization")),
        Some(format!("Bearer {token}").as_str())
    );
    Ok(())
}

#[tokio::test]
async fn users_outside_the_domains_or_without_a_verified_email_are_forbidden() -> Result {
    let server = FakeAs::start().await?;
    let verifier = verifier(&server, &["example.com"])?;
    let cases = [
        user_info("u", "person@sub.example.com", &json!(true)),
        user_info("u", "person@evil-example.com", &json!(true)),
        user_info("u", "person@example.com.evil", &json!(true)),
        user_info("u", "person@example.com", &json!(false)),
        user_info("u", "person@example.com", &json!("true")),
        Reply::json(&json!({ "sub": "u", "email": "person@example.com" })),
        Reply::json(&json!({ "sub": "u", "email_verified": true })),
    ];
    for (index, reply) in cases.into_iter().enumerate() {
        server.script("/userinfo", [reply]);
        let mut claims = server.claims(API, "u")?;
        set(&mut claims, "jti", json!(index));
        let token = sign(&claims)?;
        assert_eq!(
            authenticate(&verifier, &token).await.err(),
            Some(AuthError::Forbidden),
            "case {index}"
        );
        assert_eq!(
            authenticate(&verifier, &token).await.err(),
            Some(AuthError::Forbidden),
            "case {index}, cached"
        );
    }
    assert_eq!(server.requests("/userinfo").len(), 7, "refusals are cached");
    Ok(())
}

#[tokio::test]
async fn a_userinfo_outage_fails_closed_and_is_retried() -> Result {
    let server = FakeAs::start().await?;
    let verifier = verifier(&server, &["example.com"])?;
    let token = user_token(&server, "user-1")?;
    server.script(
        "/userinfo",
        [
            Reply::status(503),
            user_info("user-1", "person@example.com", &json!(true)),
        ],
    );

    assert_eq!(
        authenticate(&verifier, &token).await.err(),
        Some(AuthError::Unavailable)
    );
    authenticate(&verifier, &token).await?;
    assert_eq!(server.requests("/userinfo").len(), 2);
    Ok(())
}

#[tokio::test]
async fn userinfo_must_describe_the_tokens_user_and_accept_the_token() -> Result {
    let server = FakeAs::start().await?;
    let verifier = verifier(&server, &["example.com"])?;
    server.script(
        "/userinfo",
        [
            user_info("someone-else", "person@example.com", &json!(true)),
            Reply::status(401),
            Reply::status(403),
        ],
    );
    for (subject, expected) in [
        ("a", AuthError::Unauthenticated),
        ("b", AuthError::Unauthenticated),
        ("c", AuthError::Forbidden),
    ] {
        let token = user_token(&server, subject)?;
        assert_eq!(
            authenticate(&verifier, &token).await.err(),
            Some(expected),
            "{subject}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_rejected_userinfo_answer_is_asked_again() -> Result {
    let server = FakeAs::start().await?;
    let verifier = verifier(&server, &["example.com"])?;
    let token = user_token(&server, "user-1")?;
    server.script(
        "/userinfo",
        [
            Reply::status(401),
            user_info("someone-else", "person@example.com", &json!(true)),
            user_info("user-1", "person@example.com", &json!(true)),
        ],
    );

    for _ in 0..2 {
        assert_eq!(
            authenticate(&verifier, &token).await.err(),
            Some(AuthError::Unauthenticated)
        );
    }
    authenticate(&verifier, &token).await?;
    authenticate(&verifier, &token).await?;
    assert_eq!(server.requests("/userinfo").len(), 3, "admission is cached");
    Ok(())
}

#[tokio::test]
async fn concurrent_first_requests_share_one_userinfo_call() -> Result {
    let server = FakeAs::start().await?;
    let verifier = verifier(&server, &["example.com"])?;
    let token = user_token(&server, "user-1")?;
    server.script(
        "/userinfo",
        [user_info("user-1", "person@example.com", &json!(true))
            .after(std::time::Duration::from_millis(200))],
    );

    let results = futures::future::join_all((0..16).map(|_| authenticate(&verifier, &token))).await;
    for result in results {
        result?;
    }
    assert_eq!(server.requests("/userinfo").len(), 1);
    Ok(())
}

#[tokio::test]
async fn service_principals_are_not_asked_for_userinfo() -> Result {
    let server = FakeAs::start().await?;
    let verifier = verifier(&server, &["example.com"])?;
    let mut claims = server.claims(API, "machine")?;
    set(&mut claims, "azp", json!("machine"));
    let identity = authenticate(&verifier, &sign(&claims)?).await?;
    assert_eq!(identity.principal.kind, PrincipalKind::Service);
    assert!(server.requests("/userinfo").is_empty());
    assert_eq!(
        verifier.verify_user(&sign(&claims)?).await.err(),
        Some(AuthError::Forbidden),
        "a service has no UserInfo"
    );
    Ok(())
}

#[tokio::test]
async fn without_domains_users_are_admitted_without_userinfo() -> Result {
    let server = FakeAs::start().await?;
    let verifier = JwtAuthenticator::for_provider(
        &Provider::new(&server.issuer, Timeouts::default())?
            .with_target(TargetResource::Audience(API.into())),
    )?;
    authenticate(&verifier, &user_token(&server, "user-1")?).await?;
    assert!(server.requests("/userinfo").is_empty());
    Ok(())
}

#[tokio::test]
async fn a_verifier_with_an_explicit_key_endpoint_discovers_userinfo() -> Result {
    let server = FakeAs::start().await?;
    let verifier = JwtAuthenticator::with_jwks_uri(
        &server.issuer,
        API,
        &format!("{}jwks", server.issuer),
        Timeouts::default(),
    )?
    .with_email_domains(EmailDomains::new(["example.com"])?);
    server.script(
        "/userinfo",
        [user_info("user-1", "person@example.com", &json!(true))],
    );
    authenticate(&verifier, &user_token(&server, "user-1")?).await?;
    assert_eq!(server.requests("/userinfo").len(), 1);
    Ok(())
}

#[tokio::test]
async fn an_empty_domain_list_admits_any_verified_email() -> Result {
    let server = FakeAs::start().await?;
    let verifier = verifier(&server, &[])?;
    server.script(
        "/userinfo",
        [
            user_info("a", "person@anywhere.example", &json!(true)),
            user_info("b", "person@anywhere.example", &json!(false)),
        ],
    );
    authenticate(&verifier, &user_token(&server, "a")?).await?;
    assert_eq!(
        authenticate(&verifier, &user_token(&server, "b")?)
            .await
            .err(),
        Some(AuthError::Forbidden),
        "the email must still be verified"
    );
    Ok(())
}

#[test]
fn email_domains_are_dotted_names() {
    for bad in [
        "",
        " ",
        "@example.com",
        "example",
        ".example.com",
        "a b.com",
        "x/y.com",
        "https://example.com",
        "example.com:443",
    ] {
        assert_eq!(
            EmailDomains::new(["example.com", bad]),
            Err(EmailDomainsError::Invalid(bad.to_owned())),
            "{bad:?}"
        );
    }
    assert!(
        EmailDomainsError::Invalid("x/y.com".into())
            .to_string()
            .contains("\"x/y.com\"")
    );
    let domains = EmailDomains::new([" Example.COM "]).ok();
    assert!(
        domains
            .as_ref()
            .is_some_and(|d| d.allows("someone@example.com"))
    );
    assert!(domains.is_some_and(|d| !d.allows("someone@sub.example.com")));
    let any = EmailDomains::new(Vec::<String>::new()).ok();
    assert!(any.is_some_and(|d| d.allows("someone@anywhere.example")));
}
