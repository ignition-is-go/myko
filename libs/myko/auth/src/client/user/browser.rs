use std::{
    collections::HashMap,
    net::Ipv4Addr,
    time::{Duration, Instant, SystemTime},
};

use oauth2::{
    AuthType, AuthorizationCode, CsrfToken, PkceCodeChallenge, RedirectUrl, basic::BasicClient,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::{Grant, Inner, SignInFailure, SignInPhase};

const CALLBACK_PATH: &str = "/oauth/callback";

pub(super) async fn flow(inner: &Inner, callback_port: u16) -> Result<Grant, SignInFailure> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, callback_port))
        .await
        .map_err(|_| SignInFailure::provider("the sign-in callback port is unavailable"))?;
    let port = listener
        .local_addr()
        .map_err(|_| SignInFailure::provider("the sign-in callback port is unavailable"))?
        .port();
    let endpoints = inner.provider.endpoints().await.map_err(|_| {
        SignInFailure::provider("the authorization server's discovery document is unavailable")
    })?;
    let redirect = RedirectUrl::new(format!("http://127.0.0.1:{port}{CALLBACK_PATH}"))
        .map_err(|_| SignInFailure::provider("the sign-in callback URL is invalid"))?;
    let client = BasicClient::new(inner.client_id.clone())
        .set_auth_type(AuthType::RequestBody)
        .set_auth_uri(endpoints.authorization.clone())
        .set_redirect_uri(redirect)
        .set_token_uri(endpoints.token.clone());
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let mut request = client
        .authorize_url(CsrfToken::new_random)
        .set_pkce_challenge(challenge)
        .add_scopes(inner.scopes.clone());
    if let Some((name, value)) = inner.target.param() {
        request = request.add_extra_param(name, value);
    }
    let (url, state) = request.url();
    let interactive = inner.provider.timeouts().interactive;
    inner.phase.send_replace(SignInPhase::Waiting {
        verification_url: url.into(),
        verification_url_complete: None,
        user_code: None,
        expires_at: (!interactive.is_zero())
            .then(|| SystemTime::now().checked_add(interactive))
            .flatten(),
    });
    let code = callback_code(&listener, &state, inner.provider.timeouts().http).await?;
    let started = Instant::now();
    let response = client
        .exchange_code(code)
        .set_pkce_verifier(verifier)
        .request_async(inner.provider.http())
        .await
        .map_err(|_| SignInFailure::provider("the authorization code exchange failed"))?;
    Ok(Grant { response, started })
}

/// Wait for the provider's redirect carrying this attempt's `state`.
/// Requests without it, such as a stray browser fetch, are answered and ignored.
async fn callback_code(
    listener: &TcpListener,
    state: &CsrfToken,
    read_limit: Duration,
) -> Result<AuthorizationCode, SignInFailure> {
    loop {
        let (mut stream, _) = listener
            .accept()
            .await
            .map_err(|_| SignInFailure::provider("the sign-in callback failed"))?;
        let mut line = String::new();
        let mut reader = tokio::io::BufReader::new((&mut stream).take(8192));
        let read = reader.read_line(&mut line);
        let read = if read_limit.is_zero() {
            Ok(read.await)
        } else {
            tokio::time::timeout(read_limit, read).await
        };
        let params = matches!(read, Ok(Ok(1..)))
            .then(|| line.strip_prefix("GET /oauth/callback?"))
            .flatten()
            .and_then(|path| path.split_once(' ').map(|(query, _)| query))
            .map(|query| {
                url::form_urlencoded::parse(query.as_bytes())
                    .into_owned()
                    .collect::<HashMap<_, _>>()
            })
            .filter(|params| params.get("state") == Some(state.secret()));
        drop(reader);
        let Some(params) = params else {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nInvalid sign-in callback.",
                )
                .await;
            continue;
        };
        let response = if params.contains_key("code") {
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nReturn to the application to check sign-in status."
        } else {
            "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nSign-in declined."
        };
        let _ = stream.write_all(response.as_bytes()).await;
        return match (params.get("code"), params.get("error").map(String::as_str)) {
            (Some(code), _) => Ok(AuthorizationCode::new(code.clone())),
            (None, Some("access_denied")) => Err(SignInFailure::Denied),
            (None, error) => Err(SignInFailure::Provider(format!(
                "the authorization server returned {}",
                error.unwrap_or("no code")
            ))),
        };
    }
}
