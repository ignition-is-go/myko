//! Admission of user principals by the verified email their OIDC `UserInfo` reports.

use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex},
    time::SystemTime,
};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;

use myko_auth::AuthError;
use myko_auth_client::{Provider, read_json};

/// The email domains whose users a deployment admits.
///
/// A user is admitted when the authorization server's `UserInfo` reports
/// `email_verified: true` and an email whose domain equals one of these,
/// ignoring ASCII case. Subdomains are not included: list each one. An empty
/// list sets no domain rule, so any verified email is admitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmailDomains(Arc<[String]>);

/// Why an [`EmailDomains`] list was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EmailDomainsError {
    /// This entry is not a dotted domain name.
    Invalid(String),
}

impl fmt::Display for EmailDomainsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(entry) => {
                write!(f, "{entry:?} is not an email domain such as example.com")
            }
        }
    }
}

impl std::error::Error for EmailDomainsError {}

impl EmailDomains {
    /// # Errors
    /// Returns [`EmailDomainsError::Invalid`] naming the first entry that is
    /// not a dotted domain name: blank, containing `@`, `/`, `:` or
    /// whitespace, or starting or ending with `.`.
    pub fn new<I, S>(domains: I) -> Result<Self, EmailDomainsError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let domains = domains
            .into_iter()
            .map(|entry| {
                let domain = entry.as_ref().trim().to_ascii_lowercase();
                let valid = domain.contains('.')
                    && !domain.starts_with('.')
                    && !domain.ends_with('.')
                    && !domain.contains(['@', '/', ':'])
                    && !domain.chars().any(char::is_whitespace);
                valid
                    .then_some(domain)
                    .ok_or_else(|| EmailDomainsError::Invalid(entry.as_ref().to_owned()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self(domains.into()))
    }

    /// Whether `email`'s domain is listed, or no domains are. `email` need
    /// not be normalized.
    #[must_use]
    pub fn allows(&self, email: &str) -> bool {
        normalize_email(email).is_some_and(|email| {
            email.rsplit_once('@').is_some_and(|(_, domain)| {
                self.0.is_empty() || self.0.iter().any(|allowed| allowed == domain)
            })
        })
    }

    /// The normalized email of a `UserInfo` or ID token claim set this policy
    /// admits.
    ///
    /// # Errors
    /// Returns [`AuthError::Forbidden`] unless `email_verified` is `true` and the
    /// email is [allowed](Self::allows).
    pub fn admit(&self, claims: &Value) -> Result<String, AuthError> {
        verified_email(claims)
            .filter(|email| self.allows(email))
            .ok_or(AuthError::Forbidden)
    }
}

/// The lowercased, trimmed form of a plausible email address.
#[must_use]
pub fn normalize_email(value: &str) -> Option<String> {
    let email = value.trim().to_lowercase();
    let (local, domain) = email.split_once('@')?;
    (!local.is_empty()
        && !domain.is_empty()
        && domain.contains('.')
        && !domain.contains('@')
        && email.len() <= 254
        && !email.chars().any(char::is_whitespace))
    .then_some(email)
}

/// The normalized `email` of `claims` when `email_verified` is exactly `true`.
#[must_use]
pub fn verified_email(claims: &Value) -> Option<String> {
    (claims.get("email_verified") == Some(&Value::Bool(true)))
        .then(|| claims.get("email").and_then(Value::as_str))
        .flatten()
        .and_then(normalize_email)
}

const MAX_CACHED: usize = 4096;

/// A cacheable `UserInfo` answer: an admission or a definitive refusal.
type Answer = Result<Arc<Value>, AuthError>;

/// `UserInfo` answers keyed by the SHA-256 of the access token, kept until the
/// token expires. Concurrent first requests for a token share one lookup.
/// Only admissions and [`AuthError::Forbidden`] are kept: a rejected token or
/// an outage is asked again. When full, the least recently used entry goes.
#[derive(Clone)]
pub struct UserInfoCache {
    provider: Option<Provider>,
    domains: Option<EmailDomains>,
    capacity: usize,
    cache: Arc<Mutex<Entries>>,
}

#[derive(Default)]
struct Entries {
    clock: u64,
    map: HashMap<[u8; 32], Entry>,
}

struct Entry {
    expires_at: SystemTime,
    last_used: u64,
    answer: Arc<OnceCell<Answer>>,
}

impl Entries {
    /// The token's slot, inserted if absent, evicting when full.
    fn slot(
        &mut self,
        key: [u8; 32],
        expires_at: SystemTime,
        capacity: usize,
    ) -> Arc<OnceCell<Answer>> {
        let now = SystemTime::now();
        self.clock = self.clock.wrapping_add(1);
        let clock = self.clock;
        if let Some(entry) = self
            .map
            .get_mut(&key)
            .filter(|entry| entry.expires_at > now)
        {
            entry.last_used = clock;
            return entry.answer.clone();
        }
        if !self.map.contains_key(&key) && self.map.len() >= capacity {
            self.map.retain(|_, entry| entry.expires_at > now);
            if self.map.len() >= capacity
                && let Some(oldest) = self
                    .map
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(key, _)| *key)
            {
                self.map.remove(&oldest);
            }
        }
        let answer = Arc::new(OnceCell::new());
        self.map.insert(
            key,
            Entry {
                expires_at,
                last_used: clock,
                answer: answer.clone(),
            },
        );
        answer
    }
}

impl UserInfoCache {
    pub fn new(provider: Option<Provider>, domains: Option<EmailDomains>) -> Self {
        Self {
            provider,
            domains,
            capacity: MAX_CACHED,
            cache: Arc::default(),
        }
    }

    pub const fn admits_by_email(&self) -> bool {
        self.domains.is_some()
    }

    pub fn with_domains(&self, domains: Option<EmailDomains>) -> Self {
        Self {
            capacity: self.capacity,
            ..Self::new(self.provider.clone(), domains)
        }
    }

    pub fn with_http(mut self, http: reqwest::Client) -> Self {
        self.provider = self.provider.map(|provider| provider.with_http(http));
        self
    }

    /// The `UserInfo` document of the token's user, which must name `subject`
    /// and, with domains configured, pass [`EmailDomains::admit`].
    pub async fn get(
        &self,
        http: &reqwest::Client,
        token: &str,
        subject: &str,
        expires_at: SystemTime,
    ) -> Result<Arc<Value>, AuthError> {
        let key: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let slot = self.cache.lock().map_err(|_| AuthError::Unavailable)?.slot(
            key,
            expires_at,
            self.capacity,
        );
        slot.get_or_try_init(|| async {
            match self.fetch(http, token, subject).await {
                answer @ (Ok(_) | Err(AuthError::Forbidden)) => Ok(answer),
                Err(error) => Err(error),
            }
        })
        .await?
        .clone()
    }

    async fn fetch(
        &self,
        http: &reqwest::Client,
        token: &str,
        subject: &str,
    ) -> Result<Arc<Value>, AuthError> {
        let provider = self.provider.as_ref().ok_or(AuthError::Unavailable)?;
        let endpoint = provider
            .userinfo_uri()
            .await?
            .ok_or(AuthError::Unavailable)?;
        let response = http
            .get(endpoint)
            .bearer_auth(token)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| AuthError::Unavailable)?;
        match response.status() {
            reqwest::StatusCode::UNAUTHORIZED => return Err(AuthError::Unauthenticated),
            reqwest::StatusCode::FORBIDDEN => return Err(AuthError::Forbidden),
            _ => {}
        }
        let claims = read_json(response).await?;
        if claims.get("sub").and_then(Value::as_str) != Some(subject) {
            return Err(AuthError::Unauthenticated);
        }
        if let Some(domains) = &self.domains {
            domains.admit(&claims)?;
        }
        Ok(Arc::new(claims))
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use std::time::Duration;

    use crate::test_support::{FakeAs, Reply, Result};
    use myko_auth::Timeouts;
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn a_full_cache_evicts_the_least_recently_used_token() -> Result {
        let server = FakeAs::start().await?;
        let cache = UserInfoCache {
            capacity: 3,
            ..UserInfoCache::new(
                Some(Provider::new(&server.issuer, Timeouts::default())?),
                None,
            )
        };
        let http = reqwest::Client::new();
        let expires_at = SystemTime::now() + Duration::from_secs(300);
        server.script(
            "/userinfo",
            std::iter::repeat_with(|| Reply::json(&json!({ "sub": "u" }))).take(10),
        );
        let calls = || server.requests("/userinfo").len();
        for token in ["hot", "a", "b", "hot", "c", "d", "hot", "d"] {
            cache.get(&http, token, "u", expires_at).await?;
        }
        assert_eq!(calls(), 5, "hot and the newest tokens stay cached");
        cache.get(&http, "a", "u", expires_at).await?;
        assert_eq!(calls(), 6, "the least recently used token was evicted");
        Ok(())
    }
}
