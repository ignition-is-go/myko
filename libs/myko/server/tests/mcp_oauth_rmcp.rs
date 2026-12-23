//! rmcp, the official MCP Rust SDK, signs an agent in to a myko MCP endpoint
//! the way the MCP authorization specification describes: the 401 challenge
//! leads to protected-resource metadata, then authorization-server metadata,
//! client registration, PKCE authorization and a token bound to the resource.
//! A token without a required scope meets a 403 `insufficient_scope`
//! challenge, and rmcp's scope step-up obtains one that has it.
#![allow(clippy::panic_in_result_fn)]

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::future::BoxFuture;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use myko_auth::{
    AuthError, AuthenticatedIdentity, Authenticator, AuthorizationRequest as MykoRequest,
    Authorizer, Credentials, MykoAuthProvider, OAuthResource, Timeouts,
};
use myko_auth_jwt::JwtAuthenticator;
use myko_server::{GatewayAccess, MykoServer, router::route_connection_with_auth};
use rmcp::{
    ServiceExt,
    model::CallToolRequestParams,
    transport::{
        StreamableHttpClientTransport,
        auth::{AuthClient, AuthorizationCallback, AuthorizationRequest, OAuthState},
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const SCOPE: &str = "mcp:use";
const SUBJECT: &str = "agent-user";
const REDIRECT_URI: &str = "http://127.0.0.1/callback";
const CLIENT_METADATA_URL: &str = "https://client.example/mcp-client.json";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Registration {
    Dynamic,
    MetadataDocument,
}

struct Grant {
    client_id: String,
    redirect_uri: String,
    challenge: String,
    resource: String,
    scope: String,
}

#[derive(Default)]
struct AsState {
    registered: HashMap<String, Vec<String>>,
    codes: HashMap<String, Grant>,
    requests: Vec<(String, HashMap<String, String>)>,
    issued: u64,
}

/// Query and form parameters of one request; an absent parameter reads as empty.
struct Params(HashMap<String, String>);
impl Params {
    fn get(&self, name: &str) -> String {
        self.0.get(name).cloned().unwrap_or_default()
    }
}

struct Reply {
    status: u16,
    location: Option<String>,
    body: String,
}

impl Reply {
    fn json(status: u16, body: &Value) -> Self {
        Self {
            status,
            location: None,
            body: body.to_string(),
        }
    }
    fn error(code: &str) -> Self {
        Self::json(400, &json!({ "error": code }))
    }
}

/// An authorization server over real HTTP that approves every authorization
/// request. With `Registration::MetadataDocument` it also accepts the client
/// whose Client ID Metadata Document lives at [`CLIENT_METADATA_URL`]; that
/// HTTPS document is held in memory, because fetching it is the server's
/// side of CIMD and not what this test exercises.
struct FakeAs {
    issuer: String,
    registration: Registration,
    state: Mutex<AsState>,
    /// The scope of the next token, whatever was requested: an authorization
    /// server may grant less than a client asks for.
    next_grant: Mutex<Option<String>>,
}

impl FakeAs {
    async fn start(registration: Registration) -> TestResult<Arc<Self>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let fake = Arc::new(Self {
            issuer: format!("http://{}/", listener.local_addr()?),
            registration,
            state: Mutex::default(),
            next_grant: Mutex::default(),
        });
        let served = fake.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let fake = served.clone();
                tokio::spawn(async move { fake.serve(stream).await });
            }
        });
        Ok(fake)
    }

    fn requests(&self, path: &str) -> Vec<HashMap<String, String>> {
        self.state
            .lock()
            .map(|state| {
                state
                    .requests
                    .iter()
                    .filter(|(seen, _)| seen == path)
                    .map(|(_, params)| params.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn metadata(&self) -> Value {
        let issuer = &self.issuer;
        json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}authorize"),
            "token_endpoint": format!("{issuer}token"),
            "registration_endpoint": format!("{issuer}register"),
            "jwks_uri": format!("{issuer}jwks"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "authorization_response_iss_parameter_supported": true,
            "client_id_metadata_document_supported":
                self.registration == Registration::MetadataDocument,
        })
    }

    fn client_metadata_document() -> Value {
        json!({
            "client_id": CLIENT_METADATA_URL,
            "client_name": "myko conformance agent",
            "redirect_uris": [REDIRECT_URI],
            "grant_types": ["authorization_code"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        })
    }

    fn redirect_uris(&self, state: &AsState, client_id: &str) -> Vec<String> {
        if let Some(uris) = state.registered.get(client_id) {
            return uris.clone();
        }
        let document = Self::client_metadata_document();
        if self.registration == Registration::MetadataDocument
            && document.get("client_id").and_then(Value::as_str) == Some(client_id)
        {
            return serde_json::from_value(
                document.get("redirect_uris").cloned().unwrap_or_default(),
            )
            .unwrap_or_default();
        }
        Vec::new()
    }

    fn handle(&self, method: &str, path: &str, params: &Params, body: &[u8]) -> TestResult<Reply> {
        let mut state = self.state.lock().map_err(|_| "state poisoned")?;
        state.requests.push((path.to_owned(), params.0.clone()));
        match (method, path) {
            ("GET", "/.well-known/oauth-authorization-server") => {
                Ok(Reply::json(200, &self.metadata()))
            }
            ("GET", "/jwks") => Ok(Reply::json(
                200,
                &serde_json::from_str(include_str!("../../auth-client/tests/fixtures/jwks.json"))?,
            )),
            ("POST", "/register") => Self::register(&mut state, body),
            ("GET", "/authorize") => self.authorize(&mut state, params),
            ("POST", "/token") => {
                let grant = state.codes.remove(&params.get("code"));
                drop(state);
                self.token(grant, params)
            }
            _ => Ok(Reply::json(404, &json!({}))),
        }
    }

    fn register(state: &mut AsState, body: &[u8]) -> TestResult<Reply> {
        state.issued = state.issued.saturating_add(1);
        let client_id = format!("dcr-client-{}", state.issued);
        let redirect_uris: Vec<String> = serde_json::from_slice::<Value>(body)?
            .get("redirect_uris")
            .cloned()
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        state
            .registered
            .insert(client_id.clone(), redirect_uris.clone());
        Ok(Reply::json(
            201,
            &json!({
                "client_id": client_id,
                "redirect_uris": redirect_uris,
                "token_endpoint_auth_method": "none",
                "grant_types": ["authorization_code"],
                "response_types": ["code"],
            }),
        ))
    }

    fn authorize(&self, state: &mut AsState, params: &Params) -> TestResult<Reply> {
        let client_id = params.get("client_id");
        let redirect_uri = params.get("redirect_uri");
        if params.get("response_type") != "code"
            || params.get("code_challenge_method") != "S256"
            || !self
                .redirect_uris(state, &client_id)
                .contains(&redirect_uri)
        {
            return Ok(Reply::error("invalid_request"));
        }
        state.issued = state.issued.saturating_add(1);
        let code = format!("code-{}", state.issued);
        let mut location = url::Url::parse(&redirect_uri)?;
        location
            .query_pairs_mut()
            .append_pair("code", &code)
            .append_pair("state", &params.get("state"))
            .append_pair("iss", &self.issuer);
        state.codes.insert(
            code,
            Grant {
                client_id,
                redirect_uri,
                challenge: params.get("code_challenge"),
                resource: params.get("resource"),
                scope: params.get("scope"),
            },
        );
        Ok(Reply {
            status: 302,
            location: Some(location.into()),
            body: String::new(),
        })
    }

    fn token(&self, grant: Option<Grant>, params: &Params) -> TestResult<Reply> {
        let Some(grant) = grant else {
            return Ok(Reply::error("invalid_grant"));
        };
        if params.get("grant_type") != "authorization_code"
            || params.get("client_id") != grant.client_id
            || params.get("redirect_uri") != grant.redirect_uri
            || params.get("resource") != grant.resource
            || URL_SAFE_NO_PAD.encode(Sha256::digest(params.get("code_verifier")))
                != grant.challenge
        {
            return Ok(Reply::error("invalid_grant"));
        }
        let scope = self
            .next_grant
            .lock()
            .map_err(|_| "poisoned")?
            .take()
            .unwrap_or(grant.scope);
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("fixture-key".into());
        let access_token = encode(
            &header,
            &json!({
                "iss": self.issuer,
                "aud": grant.resource,
                "sub": SUBJECT,
                "client_id": grant.client_id,
                "scope": scope,
                "iat": now,
                "exp": now.saturating_add(300),
            }),
            &EncodingKey::from_rsa_pem(include_bytes!(
                "../../auth-client/tests/fixtures/test-key.pem"
            ))?,
        )?;
        Ok(Reply::json(
            200,
            &json!({
                "access_token": access_token,
                "token_type": "Bearer",
                "expires_in": 300,
                "scope": scope,
            }),
        ))
    }

    async fn serve(&self, mut stream: TcpStream) -> TestResult {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        let split = loop {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Err("incomplete request".into());
            }
            bytes.extend_from_slice(chunk.get(..n).ok_or("chunk")?);
            if let Some(at) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break at;
            }
        };
        let head = String::from_utf8(bytes.get(..split).ok_or("head")?.to_vec())?;
        let mut words = head.split_whitespace();
        let method = words.next().ok_or("method")?.to_owned();
        let target = words.next().ok_or("target")?.to_owned();
        let length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>())
            })
            .transpose()?
            .unwrap_or(0);
        let mut body = bytes.get(split.saturating_add(4)..).ok_or("body")?.to_vec();
        while body.len() < length {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Err("incomplete body".into());
            }
            body.extend_from_slice(chunk.get(..n).ok_or("chunk")?);
        }
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let form: &[u8] = if path == "/register" { &[] } else { &body };
        let params = Params(
            url::form_urlencoded::parse(query.as_bytes())
                .chain(url::form_urlencoded::parse(form))
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect(),
        );
        let reply = self.handle(&method, path, &params, &body)?;
        let location = reply
            .location
            .map(|location| format!("Location: {location}\r\n"))
            .unwrap_or_default();
        stream
            .write_all(
                format!(
                    "HTTP/1.1 {} Reply\r\nContent-Type: application/json\r\n{location}\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.status,
                    reply.body.len(),
                    reply.body
                )
                .as_bytes(),
            )
            .await?;
        Ok(())
    }
}

/// Verifies with myko's own JWT authenticator and records whom it admitted.
struct Recording {
    jwt: JwtAuthenticator,
    admitted: Arc<Mutex<Vec<String>>>,
}
impl Authenticator for Recording {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async move {
            let identity = self.jwt.authenticate(credentials).await?;
            if let Ok(mut admitted) = self.admitted.lock() {
                admitted.push(identity.principal.subject.clone());
            }
            Ok(identity)
        })
    }

    fn authenticate_for<'a>(
        &'a self,
        credentials: Credentials,
        audience: &'a str,
    ) -> BoxFuture<'a, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async move {
            let identity = self.jwt.authenticate_for(credentials, audience).await?;
            if let Ok(mut admitted) = self.admitted.lock() {
                admitted.push(identity.principal.subject.clone());
            }
            Ok(identity)
        })
    }
}
struct AllowAll;
impl Authorizer for AllowAll {
    fn authorize(&self, _: &AuthenticatedIdentity, _: MykoRequest<'_>) -> Result<(), AuthError> {
        Ok(())
    }
}

struct Run {
    fake: Arc<FakeAs>,
    origin: String,
    challenge: String,
    admitted: Vec<String>,
}

struct Served {
    origin: String,
    mcp_url: String,
    admitted: Arc<Mutex<Vec<String>>>,
    accept: tokio::task::JoinHandle<()>,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// A myko server configured with [`MykoAuthProvider::with_oauth`] for its
/// origin, after `resource` adjusts that origin's resource. Connections are
/// routed directly, without a server builder, so the MCP resource comes from
/// `with_oauth`'s own default derivation.
async fn serve_myko(
    fake: &FakeAs,
    resource: impl FnOnce(OAuthResource) -> Result<OAuthResource, AuthError>,
) -> TestResult<Served> {
    serve_with(fake, |provider, origin| {
        Ok(provider.with_oauth(resource(origin)?))
    })
    .await
}

async fn serve_with(
    fake: &FakeAs,
    configure: impl FnOnce(MykoAuthProvider, OAuthResource) -> Result<MykoAuthProvider, AuthError>,
) -> TestResult<Served> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let admitted = Arc::new(Mutex::new(Vec::new()));
    let jwt = JwtAuthenticator::with_jwks_uri(
        &fake.issuer,
        &origin,
        &format!("{}jwks", fake.issuer),
        Timeouts::default(),
    )?;
    let provider = Arc::new(configure(
        MykoAuthProvider::new(
            Arc::new(Recording {
                jwt,
                admitted: admitted.clone(),
            }),
            Arc::new(AllowAll),
        ),
        OAuthResource::new(origin.clone(), vec![fake.issuer.clone()])?,
    )?);
    let server = Arc::new(MykoServer::builder().build());
    let accept = tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            let ctx = Arc::new(server.ctx());
            let info = server.server_info();
            let provider = provider.clone();
            tokio::spawn(async move {
                route_connection_with_auth(stream, peer, ctx, info, GatewayAccess::Full, provider)
                    .await
            });
        }
    });
    Ok(Served {
        mcp_url: format!("{origin}/myko/mcp"),
        origin,
        admitted,
        accept,
    })
}

/// Follow an authorization URL as a user who approves it, returning the
/// redirect back to the client.
async fn approve(authorization_url: &str) -> TestResult<String> {
    let consent = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .get(authorization_url)
        .send()
        .await?;
    assert_eq!(consent.status(), reqwest::StatusCode::FOUND);
    Ok(consent
        .headers()
        .get("location")
        .ok_or("authorization must redirect back to the client")?
        .to_str()?
        .to_owned())
}

/// The challenge an anonymous tool call meets.
async fn anonymous_challenge(mcp_url: &str) -> TestResult<String> {
    let anonymous = ().serve(StreamableHttpClientTransport::from_uri(mcp_url.to_owned())).await?;
    let denied = anonymous
        .call_tool(CallToolRequestParams::new("connection_status"))
        .await
        .err()
        .ok_or("an anonymous tool call must be challenged")?;
    let challenge = denied
        .auth_challenge()
        .ok_or("the denial must carry a WWW-Authenticate challenge")?
        .to_owned();
    anonymous.cancel().await?;
    Ok(challenge)
}

/// Authorize rmcp from `challenge` the way an agent would.
async fn authorize(
    mcp_url: &str,
    challenge: &str,
    registration: Registration,
) -> TestResult<AuthClient<rmcp_reqwest::Client>> {
    let mut oauth = OAuthState::new(mcp_url, None).await?;
    let mut request = AuthorizationRequest::new(REDIRECT_URI)
        .with_challenge(challenge.to_owned())
        .with_client_name("myko conformance agent");
    if registration == Registration::MetadataDocument {
        request = request.with_client_metadata_url(CLIENT_METADATA_URL);
    }
    oauth.start_authorization(request).await?;
    let callback = approve(&oauth.get_authorization_url().await?).await?;
    oauth.handle_callback_url(&callback).await?;
    let manager = oauth
        .into_authorization_manager()
        .ok_or("the callback must leave rmcp authorized")?;
    Ok(AuthClient::new(rmcp_reqwest::Client::new(), manager))
}

fn transport(
    client: &AuthClient<rmcp_reqwest::Client>,
    mcp_url: &str,
) -> StreamableHttpClientTransport<AuthClient<rmcp_reqwest::Client>> {
    StreamableHttpClientTransport::with_client(
        client.clone(),
        StreamableHttpClientTransportConfig::with_uri(mcp_url.to_owned()),
    )
}

async fn sign_in_with_rmcp(registration: Registration) -> TestResult<Run> {
    let fake = FakeAs::start(registration).await?;
    let served = serve_myko(&fake, |resource| resource.with_scopes(vec![SCOPE.into()])).await?;
    let challenge = anonymous_challenge(&served.mcp_url).await?;
    let client = authorize(&served.mcp_url, &challenge, registration).await?;

    let agent = ().serve(transport(&client, &served.mcp_url)).await?;
    let status = agent
        .call_tool(CallToolRequestParams::new("connection_status"))
        .await?;
    assert_ne!(status.is_error, Some(true), "{status:?}");
    agent.cancel().await?;

    let admitted = served.admitted.lock().map_err(|_| "poisoned")?.clone();
    Ok(Run {
        fake,
        origin: served.origin.clone(),
        challenge,
        admitted,
    })
}

fn assert_resource_bound_sign_in(run: &Run) {
    assert_eq!(
        run.challenge,
        format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/myko/mcp\", scope=\"{SCOPE}\"",
            run.origin
        )
    );
    let authorize = run.fake.requests("/authorize");
    let token = run.fake.requests("/token");
    assert_eq!(authorize.len(), 1);
    assert_eq!(token.len(), 1);
    for request in authorize.iter().chain(&token) {
        assert_eq!(
            request.get("resource"),
            Some(&format!("{}/myko/mcp", run.origin)),
            "RFC 8707 resource"
        );
    }
    assert_eq!(
        authorize.first().and_then(|request| request.get("scope")),
        Some(&SCOPE.to_owned())
    );
    assert!(run.admitted.iter().any(|subject| subject == SUBJECT));
}

#[tokio::test]
async fn rmcp_registers_dynamically_when_no_metadata_documents_are_supported() -> TestResult {
    let run = sign_in_with_rmcp(Registration::Dynamic).await?;
    assert_resource_bound_sign_in(&run);
    let registered = run.fake.requests("/register");
    assert_eq!(registered.len(), 1);
    assert_eq!(
        run.fake
            .requests("/token")
            .first()
            .and_then(|request| request.get("client_id")),
        Some(&"dcr-client-1".to_owned())
    );
    Ok(())
}

#[tokio::test]
async fn rmcp_prefers_a_client_id_metadata_document_over_registration() -> TestResult {
    let run = sign_in_with_rmcp(Registration::MetadataDocument).await?;
    assert_resource_bound_sign_in(&run);
    assert!(run.fake.requests("/register").is_empty());
    for path in ["/authorize", "/token"] {
        assert_eq!(
            run.fake
                .requests(path)
                .first()
                .and_then(|request| request.get("client_id")),
            Some(&CLIENT_METADATA_URL.to_owned()),
            "{path}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn rmcp_steps_up_when_its_token_lacks_a_required_scope() -> TestResult {
    let fake = FakeAs::start(Registration::Dynamic).await?;
    let served = serve_myko(&fake, |resource| {
        resource.with_required_scopes(vec![SCOPE.into()])
    })
    .await?;
    let challenge = anonymous_challenge(&served.mcp_url).await?;
    assert!(
        challenge.ends_with(&format!(", scope=\"{SCOPE}\"")),
        "required scopes are advertised: {challenge}"
    );
    *fake.next_grant.lock().map_err(|_| "poisoned")? = Some(String::new());
    let client = authorize(&served.mcp_url, &challenge, Registration::Dynamic).await?;

    let refused = ()
        .serve(transport(&client, &served.mcp_url))
        .await
        .err()
        .ok_or("a token without the required scope must be refused")?;
    assert_eq!(
        refused.auth_challenge(),
        Some(
            format!(
                "Bearer error=\"insufficient_scope\", scope=\"{SCOPE}\", \
                 resource_metadata=\"{}/.well-known/oauth-protected-resource/myko/mcp\"",
                served.origin
            )
            .as_str()
        )
    );
    assert!(
        served.admitted.lock().map_err(|_| "poisoned")?.len() == 1,
        "the token was authenticated before its scope was checked"
    );

    let upgrade = client
        .auth_manager
        .lock()
        .await
        .request_scope_upgrade(SCOPE)
        .await?;
    let callback = AuthorizationCallback::from_redirect_url(&approve(&upgrade).await?)?;
    client
        .auth_manager
        .lock()
        .await
        .exchange_code_for_token_with_issuer(
            &callback.code,
            &callback.csrf_token,
            callback.issuer.as_deref(),
        )
        .await?;

    let agent = ().serve(transport(&client, &served.mcp_url)).await?;
    let status = agent
        .call_tool(CallToolRequestParams::new("connection_status"))
        .await?;
    assert_ne!(status.is_error, Some(true), "{status:?}");
    agent.cancel().await?;

    let authorize = fake.requests("/authorize");
    assert_eq!(authorize.len(), 2, "one sign-in, one step-up");
    assert!(
        authorize
            .last()
            .and_then(|request| request.get("scope"))
            .is_some_and(|scope| scope.split(' ').any(|s| s == SCOPE)),
        "the step-up asks for the required scope"
    );
    Ok(())
}

#[tokio::test]
async fn unauthenticated_mcp_responses_carry_the_configured_hint() -> TestResult {
    let fake = FakeAs::start(Registration::Dynamic).await?;
    let mut hint = serde_json::Map::new();
    hint.insert(
        "device_authorization".into(),
        json!({"url": "https://login.example/device"}),
    );
    hint.insert("error".into(), json!("overridden"));
    let served = serve_myko(&fake, |resource| {
        Ok(resource.with_unauthenticated_hint(hint))
    })
    .await?;

    let denied = reqwest::Client::new()
        .post(&served.mcp_url)
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "connection_status", "arguments": {}}}))
        .send()
        .await?;
    assert_eq!(denied.status(), reqwest::StatusCode::UNAUTHORIZED);
    let header = |name: &str| {
        denied
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    assert_eq!(
        header("www-authenticate"),
        Some(format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/myko/mcp\"",
            served.origin
        ))
    );
    assert_eq!(header("cache-control").as_deref(), Some("no-store"));
    let body: Value = denied.json().await?;
    assert_eq!(
        body.get("error"),
        Some(&json!("authentication_required")),
        "the hint cannot replace the error"
    );
    assert_eq!(
        body.pointer("/device_authorization/url"),
        Some(&json!("https://login.example/device"))
    );
    Ok(())
}

/// A token from `fake`'s issuer for `audience`, as if issued for another resource.
fn token_for(fake: &FakeAs, audience: &str) -> TestResult<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("fixture-key".into());
    Ok(encode(
        &header,
        &json!({
            "iss": fake.issuer,
            "aud": audience,
            "sub": SUBJECT,
            "scope": SCOPE,
            "iat": now,
            "exp": now.saturating_add(300),
        }),
        &EncodingKey::from_rsa_pem(include_bytes!(
            "../../auth-client/tests/fixtures/test-key.pem"
        ))?,
    )?)
}

async fn metadata(url: &str) -> TestResult<Value> {
    Ok(reqwest::get(url).await?.error_for_status()?.json().await?)
}

#[tokio::test]
async fn with_oauth_makes_the_mcp_endpoint_its_own_protected_resource() -> TestResult {
    let fake = FakeAs::start(Registration::Dynamic).await?;
    let served = serve_myko(&fake, |resource| resource.with_scopes(vec![SCOPE.into()])).await?;
    let api = served.origin.clone();
    let mcp = format!("{api}/myko/mcp");

    let challenge = anonymous_challenge(&served.mcp_url).await?;
    assert_eq!(
        challenge,
        format!(
            "Bearer resource_metadata=\"{api}/.well-known/oauth-protected-resource/myko/mcp\", scope=\"{SCOPE}\""
        ),
        "the MCP challenge names the MCP endpoint's own metadata"
    );
    assert_eq!(
        metadata(&format!(
            "{api}/.well-known/oauth-protected-resource/myko/mcp"
        ))
        .await?
        .get("resource"),
        Some(&json!(mcp))
    );
    assert_eq!(
        metadata(&format!("{api}/.well-known/oauth-protected-resource"))
            .await?
            .get("resource"),
        Some(&json!(api)),
        "the root metadata keeps describing the API, which service clients read"
    );

    let client = authorize(&served.mcp_url, &challenge, Registration::Dynamic).await?;
    for request in fake
        .requests("/authorize")
        .iter()
        .chain(&fake.requests("/token"))
    {
        assert_eq!(
            request.get("resource"),
            Some(&mcp),
            "RFC 8707 resource is the MCP endpoint"
        );
    }
    let agent = ().serve(transport(&client, &served.mcp_url)).await?;
    let status = agent
        .call_tool(CallToolRequestParams::new("connection_status"))
        .await?;
    assert_ne!(status.is_error, Some(true), "{status:?}");
    agent.cancel().await?;

    let api_token = token_for(&fake, &api)?;
    let refused = reqwest::Client::new()
        .post(&served.mcp_url)
        .bearer_auth(api_token)
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .send()
        .await?;
    assert_eq!(
        refused.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "a token issued for the API does not open the MCP endpoint"
    );
    Ok(())
}

/// An authenticated MCP request, whose status is the server's verdict on `token`.
async fn list_tools(mcp_url: &str, token: &str) -> TestResult<reqwest::Response> {
    Ok(reqwest::Client::new()
        .post(mcp_url)
        .bearer_auth(token)
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .send()
        .await?)
}

#[tokio::test]
async fn only_tokens_from_the_advertised_provider_for_this_endpoint_are_admitted() -> TestResult {
    let provider = FakeAs::start(Registration::Dynamic).await?;
    let stranger = FakeAs::start(Registration::Dynamic).await?;
    let served = serve_myko(&provider, Ok).await?;
    let resource_metadata = format!(
        "{}/.well-known/oauth-protected-resource/myko/mcp",
        served.origin
    );
    assert_eq!(
        metadata(&resource_metadata)
            .await?
            .get("authorization_servers"),
        Some(&json!([provider.issuer])),
        "clients are sent to the external provider and nowhere else"
    );

    let admitted = list_tools(&served.mcp_url, &token_for(&provider, &served.mcp_url)?).await?;
    assert_eq!(admitted.status(), reqwest::StatusCode::OK);

    for (token, why) in [
        (
            token_for(&provider, "https://other.example/myko/mcp")?,
            "issued for another server",
        ),
        (
            token_for(&stranger, &served.mcp_url)?,
            "issued by a provider the server does not name",
        ),
        ("myko_access_opaque".to_owned(), "not a provider's token"),
    ] {
        let refused = list_tools(&served.mcp_url, &token).await?;
        assert_eq!(refused.status(), reqwest::StatusCode::UNAUTHORIZED, "{why}");
        assert_eq!(
            refused
                .headers()
                .get("www-authenticate")
                .and_then(|value| value.to_str().ok()),
            Some(format!("Bearer resource_metadata=\"{resource_metadata}\"").as_str()),
            "{why}: the refusal leads back to the provider"
        );
    }
    Ok(())
}
