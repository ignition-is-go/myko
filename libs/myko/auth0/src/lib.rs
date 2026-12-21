//! Auth0 verifies identity. The consuming app supplies local authorization.
//!
//! Auth0 is a standard OAuth 2.0 and OIDC provider, so token acquisition and
//! verification live in `myko-auth-client` and `myko-auth-jwt`: build a
//! [`myko_auth_client::Provider`]
//! for the tenant's issuer with [`TargetResource::Audience`] set to the API
//! identifier, and verify its tokens with `myko_auth_jwt::JwtAuthenticator`.
//! This crate keeps Auth0's hosted login methods in [`login`].
//!
//! [`TargetResource::Audience`]: myko_auth_client::TargetResource::Audience
use std::time::Duration;

use myko_auth::Timeouts;

pub mod login;

/// The HTTP limit hosted login has always used.
const LEGACY_TIMEOUTS: Timeouts = Timeouts {
    http: Duration::from_secs(10),
    interactive: Duration::ZERO,
};

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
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
}
