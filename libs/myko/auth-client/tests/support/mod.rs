//! A local OAuth 2.0 / OIDC authorization server over real HTTP.
//!
//! It serves a discovery document and the fixture signing keys, and answers
//! every other path from a per-path queue of scripted replies. Each request
//! is recorded so tests can assert what the authorization server observed.
#![allow(dead_code)]

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

pub type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub head: String,
    pub body: String,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    pub fn form(&self, name: &str) -> Option<String> {
        url::form_urlencoded::parse(self.body.as_bytes())
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }
}

#[derive(Clone)]
pub struct Reply {
    status: u16,
    body: String,
    delay: Duration,
}

impl Reply {
    pub fn json(body: &Value) -> Self {
        Self {
            status: 200,
            body: body.to_string(),
            delay: Duration::ZERO,
        }
    }

    pub fn error(code: &str) -> Self {
        Self {
            status: 400,
            body: json!({ "error": code }).to_string(),
            delay: Duration::ZERO,
        }
    }

    pub const fn status(status: u16) -> Self {
        Self {
            status,
            body: String::new(),
            delay: Duration::ZERO,
        }
    }

    pub fn token(access: &str, refresh: Option<&str>, expires_in: u64) -> Self {
        let mut body = json!({
            "access_token": access,
            "token_type": "Bearer",
            "expires_in": expires_in,
        });
        if let (Some(refresh), Some(object)) = (refresh, body.as_object_mut()) {
            object.insert("refresh_token".into(), json!(refresh));
        }
        Self::json(&body)
    }

    #[must_use]
    pub const fn after(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

#[derive(Default)]
struct State {
    scripts: HashMap<String, VecDeque<Reply>>,
    requests: Vec<Request>,
}

pub struct FakeAs {
    pub issuer: String,
    state: Arc<Mutex<State>>,
}

impl FakeAs {
    pub async fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let issuer = format!("http://{}/", listener.local_addr()?);
        let state = Arc::new(Mutex::new(State::default()));
        let served = state.clone();
        let origin = issuer.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = served.clone();
                let origin = origin.clone();
                tokio::spawn(async move {
                    let _ = serve(stream, &origin, &state).await;
                });
            }
        });
        Ok(Self { issuer, state })
    }

    /// Queue replies for a path such as `"/token"`, served in order.
    pub fn script(&self, path: &str, replies: impl IntoIterator<Item = Reply>) {
        if let Ok(mut state) = self.state.lock() {
            state
                .scripts
                .entry(path.to_owned())
                .or_default()
                .extend(replies);
        }
    }

    pub fn requests(&self, path: &str) -> Vec<Request> {
        self.state
            .lock()
            .map(|state| {
                state
                    .requests
                    .iter()
                    .filter(|request| request.path.split('?').next() == Some(path))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Claims for a token this server issued for `audience`, valid for five minutes.
    pub fn claims(&self, audience: &str, subject: &str) -> Result<Value> {
        let exp = SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_secs()
            .saturating_add(300);
        Ok(json!({ "iss": self.issuer, "aud": audience, "sub": subject, "exp": exp }))
    }
}

/// An RS256 token signed with the fixture key every fake server publishes.
pub fn sign(claims: &Value) -> Result<String> {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("fixture-key".into());
    let key = EncodingKey::from_rsa_pem(include_bytes!("../fixtures/test-key.pem"))?;
    Ok(encode(&header, claims, &key)?)
}

/// Add or replace one claim.
pub fn set(claims: &mut Value, key: &str, value: Value) {
    if let Some(object) = claims.as_object_mut() {
        object.insert(key.to_owned(), value);
    }
}

fn discovery(issuer: &str) -> Value {
    json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}authorize"),
        "token_endpoint": format!("{issuer}token"),
        "device_authorization_endpoint": format!("{issuer}device"),
        "jwks_uri": format!("{issuer}jwks"),
        "userinfo_endpoint": format!("{issuer}userinfo"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["RS256"],
    })
}

async fn serve(mut stream: TcpStream, issuer: &str, state: &Mutex<State>) -> Result {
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
    let path = words.next().ok_or("path")?.to_owned();
    let mut request = Request {
        method,
        path,
        head,
        body: String::new(),
    };
    let length = request
        .header("content-length")
        .map(str::parse::<usize>)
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
    request.body = String::from_utf8(body)?;
    let route = request
        .path
        .split('?')
        .next()
        .unwrap_or_default()
        .to_owned();
    let reply = {
        let mut state = state.lock().map_err(|_| "state poisoned")?;
        state.requests.push(request);
        match route.as_str() {
            "/.well-known/openid-configuration" => Some(Reply::json(&discovery(issuer))),
            "/jwks" => Some(Reply::json(&serde_json::from_str(include_str!(
                "../fixtures/jwks.json"
            ))?)),
            other => state.scripts.get_mut(other).and_then(VecDeque::pop_front),
        }
    }
    .unwrap_or_else(|| Reply {
        status: 404,
        body: "{}".into(),
        delay: Duration::ZERO,
    });
    tokio::time::sleep(reply.delay).await;
    let reason = if reply.status == 200 { "OK" } else { "Error" };
    stream
        .write_all(
            format!(
                "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                reply.status,
                reply.body.len(),
                reply.body
            )
            .as_bytes(),
        )
        .await?;
    Ok(())
}
