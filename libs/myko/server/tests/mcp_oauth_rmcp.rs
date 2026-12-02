//! rmcp, the official MCP Rust SDK, signs an agent in to a myko MCP endpoint
//! the way the MCP authorization specification describes: the 401 challenge
//! leads to protected-resource metadata, then authorization-server metadata,
//! client registration, PKCE authorization and a token bound to the resource.
#![allow(clippy::panic_in_result_fn)]

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use futures_util::future::BoxFuture;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use myko_auth::{
    AuthError, AuthenticatedIdentity, Authenticator, AuthorizationRequest as MykoRequest,
    Authorizer, Credentials, MykoAuthProvider, OAuthResource, Timeouts, jwt::JwtAuthenticator,
    oauth::pkce_challenge,
};
use myko_server::{GatewayAccess, MykoServer, router::route_connection_with_auth};
use rmcp::{
    ServiceExt,
    model::CallToolRequestParams,
    transport::{
        StreamableHttpClientTransport,
        auth::{AuthClient, AuthorizationRequest, OAuthState},
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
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
}

impl FakeAs {
    async fn start(registration: Registration) -> TestResult<Arc<Self>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let fake = Arc::new(Self {
            issuer: format!("http://{}/", listener.local_addr()?),
            registration,
            state: Mutex::default(),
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
                &serde_json::from_str(include_str!("../../auth/tests/fixtures/jwks.json"))?,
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
            || pkce_challenge(&params.get("code_verifier")).ok() != Some(grant.challenge)
        {
            return Ok(Reply::error("invalid_grant"));
        }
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
                "scope": grant.scope,
                "iat": now,
                "exp": now.saturating_add(300),
            }),
            &EncodingKey::from_rsa_pem(include_bytes!("../../auth/tests/fixtures/test-key.pem"))?,
        )?;
        Ok(Reply::json(
            200,
            &json!({
                "access_token": access_token,
                "token_type": "Bearer",
                "expires_in": 300,
                "scope": grant.scope,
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

async fn sign_in_with_rmcp(registration: Registration) -> TestResult<Run> {
    let fake = FakeAs::start(registration).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let admitted = Arc::new(Mutex::new(Vec::new()));
    let jwt = JwtAuthenticator::with_jwks_uri(
        &fake.issuer,
        &origin,
        &format!("{}jwks", fake.issuer),
        Timeouts::default(),
    )?;
    let provider = Arc::new(
        MykoAuthProvider::new(
            Arc::new(Recording {
                jwt,
                admitted: admitted.clone(),
            }),
            Arc::new(AllowAll),
        )
        .with_mcp_oauth(
            OAuthResource::new(origin.clone(), vec![fake.issuer.clone()])?
                .with_scopes(vec![SCOPE.into()])?,
        ),
    );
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
    let mcp_url = format!("{origin}/myko/mcp");

    let anonymous = ().serve(StreamableHttpClientTransport::from_uri(mcp_url.clone())).await?;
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

    let mut oauth = OAuthState::new(mcp_url.as_str(), None).await?;
    let mut request = AuthorizationRequest::new(REDIRECT_URI)
        .with_challenge(challenge.clone())
        .with_client_name("myko conformance agent");
    if registration == Registration::MetadataDocument {
        request = request.with_client_metadata_url(CLIENT_METADATA_URL);
    }
    oauth.start_authorization(request).await?;
    let consent = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .get(oauth.get_authorization_url().await?)
        .send()
        .await?;
    assert_eq!(consent.status(), reqwest::StatusCode::FOUND);
    let callback = consent
        .headers()
        .get("location")
        .ok_or("authorization must redirect back to the client")?
        .to_str()?
        .to_owned();
    oauth.handle_callback_url(&callback).await?;
    let manager = oauth
        .into_authorization_manager()
        .ok_or("the callback must leave rmcp authorized")?;

    let agent = ()
        .serve(StreamableHttpClientTransport::with_client(
            AuthClient::new(rmcp_reqwest::Client::new(), manager),
            StreamableHttpClientTransportConfig::with_uri(mcp_url),
        ))
        .await?;
    let status = agent
        .call_tool(CallToolRequestParams::new("connection_status"))
        .await?;
    assert_ne!(status.is_error, Some(true), "{status:?}");
    agent.cancel().await?;
    accept.abort();

    let admitted = admitted.lock().map_err(|_| "poisoned")?.clone();
    Ok(Run {
        fake,
        origin,
        challenge,
        admitted,
    })
}

fn assert_resource_bound_sign_in(run: &Run) {
    assert_eq!(
        run.challenge,
        format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\", scope=\"{SCOPE}\"",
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
            Some(&run.origin),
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
