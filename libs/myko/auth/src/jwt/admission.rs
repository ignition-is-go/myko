//! Admission of user principals by the verified email their OIDC `UserInfo` reports.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::SystemTime,
};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    AuthError,
    client::{Provider, read_json},
};

/// The email domains whose users a deployment admits.
///
/// A user is admitted when the authorization server's `UserInfo` reports
/// `email_verified: true` and an email whose domain equals one of these,
/// ignoring ASCII case. Subdomains are not included: list each one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmailDomains(Arc<[String]>);

impl EmailDomains {
    /// # Errors
    /// Returns [`AuthError::Unavailable`] for an empty list, or an entry that
    /// is not a dotted domain name: blank, containing `@`, `/` or whitespace,
    /// or starting or ending with `.`.
    pub fn new<I, S>(domains: I) -> Result<Self, AuthError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let domains = domains
            .into_iter()
            .map(|domain| {
                let domain = domain.as_ref().trim().to_ascii_lowercase();
                let valid = domain.contains('.')
                    && !domain.starts_with('.')
                    && !domain.ends_with('.')
                    && !domain.contains(['@', '/'])
                    && !domain.chars().any(char::is_whitespace);
                valid.then_some(domain).ok_or(AuthError::Unavailable)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if domains.is_empty() {
            return Err(AuthError::Unavailable);
        }
        Ok(Self(domains.into()))
    }

    /// Whether `email`'s domain is listed. `email` need not be normalized.
    #[must_use]
    pub fn allows(&self, email: &str) -> bool {
        normalize_email(email).is_some_and(|email| {
            email
                .rsplit_once('@')
                .is_some_and(|(_, domain)| self.0.iter().any(|allowed| allowed == domain))
        })
    }

    /// The normalized email of a `UserInfo` or ID token claim set this policy
    /// admits.
    ///
    /// # Errors
    /// Returns [`AuthError::Forbidden`] unless `email_verified` is `true` and
    /// the email's domain is listed.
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

/// `UserInfo` answers keyed by the SHA-256 of the access token, kept until the
/// token expires. Outages are never cached.
#[derive(Clone)]
pub(super) struct UserInfoCache {
    provider: Option<Provider>,
    domains: Option<EmailDomains>,
    cache: Arc<Mutex<HashMap<[u8; 32], Cached>>>,
}

struct Cached {
    expires_at: SystemTime,
    answer: Result<Arc<Value>, AuthError>,
}

impl UserInfoCache {
    pub(super) fn new(provider: Option<Provider>, domains: Option<EmailDomains>) -> Self {
        Self {
            provider,
            domains,
            cache: Arc::default(),
        }
    }

    pub(super) const fn admits_by_email(&self) -> bool {
        self.domains.is_some()
    }

    pub(super) fn with_domains(&self, domains: Option<EmailDomains>) -> Self {
        Self::new(self.provider.clone(), domains)
    }

    pub(super) fn with_http(mut self, http: reqwest::Client) -> Self {
        self.provider = self.provider.map(|provider| provider.with_http(http));
        self
    }

    /// The `UserInfo` document of the token's user, which must name `subject`
    /// and, with domains configured, pass [`EmailDomains::admit`].
    pub(super) async fn get(
        &self,
        http: &reqwest::Client,
        token: &str,
        subject: &str,
        expires_at: SystemTime,
    ) -> Result<Arc<Value>, AuthError> {
        let key: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let now = SystemTime::now();
        if let Some(cached) = self
            .cache
            .lock()
            .map_err(|_| AuthError::Unavailable)?
            .get(&key)
            .filter(|cached| cached.expires_at > now)
        {
            return cached.answer.clone();
        }
        let answer = self.fetch(http, token, subject).await;
        if answer != Err(AuthError::Unavailable) {
            let mut cache = self.cache.lock().map_err(|_| AuthError::Unavailable)?;
            if cache.len() >= MAX_CACHED {
                cache.retain(|_, cached| cached.expires_at > now);
            }
            if cache.len() < MAX_CACHED {
                cache.insert(
                    key,
                    Cached {
                        expires_at,
                        answer: answer.clone(),
                    },
                );
            }
        }
        answer
    }

    async fn fetch(
        &self,
        http: &reqwest::Client,
        token: &str,
        subject: &str,
    ) -> Result<Arc<Value>, AuthError> {
        let provider = self.provider.as_ref().ok_or(AuthError::Unavailable)?;
        let endpoint = provider
            .endpoints()
            .await?
            .userinfo
            .clone()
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
