use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{Mutex, PoisonError},
};

use sha2::{Digest, Sha256};

use super::{PublicClient, TargetResource};
use crate::AuthError;

/// Names one refresh token in a [`TokenStore`].
///
/// Derived from everything that decides what the token can be used for: the
/// issuer, the client, the target API and the requested scopes. Two sign-ins
/// share a key, and so a token, only when a token from one serves the other.
/// It is a hex digest, safe to use as a keyring entry or file name.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct StoreKey(String);

impl StoreKey {
    pub(crate) fn derive(issuer: &str, client: &PublicClient, target: &TargetResource) -> Self {
        let mut scopes: Vec<&str> = client.scopes.iter().map(String::as_str).collect();
        scopes.sort_unstable();
        scopes.dedup();
        let (param, api) = target.param().unwrap_or_default();
        Self::digest(
            [issuer, &client.client_id, param, api]
                .into_iter()
                .chain(scopes),
        )
    }

    /// The key for the same sign-in kept apart under `scope`, such as the
    /// server it was made for when several servers share one authorization
    /// server.
    #[must_use]
    pub fn scoped(&self, scope: &str) -> Self {
        Self::digest([self.as_str(), scope])
    }

    /// Each part is length-prefixed, so no two part lists hash alike.
    fn digest<'a>(parts: impl IntoIterator<Item = &'a str>) -> Self {
        let mut hash = Sha256::new();
        for part in parts {
            hash.update(u64::try_from(part.len()).unwrap_or(u64::MAX).to_be_bytes());
            hash.update(part.as_bytes());
        }
        let mut hex = String::with_capacity(64);
        for byte in hash.finalize() {
            let _ = write!(hex, "{byte:02x}");
        }
        Self(hex)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Keeps refresh tokens between runs of an app.
///
/// Implementations must not log tokens. Every operation is fallible so that a
/// store that cannot be reached is reported rather than silently forgetting.
pub trait TokenStore: Send + Sync {
    /// # Errors
    /// Returns an error if the store cannot be read.
    fn load(&self, key: &StoreKey) -> Result<Option<String>, AuthError>;
    /// # Errors
    /// Returns an error if the store cannot be updated.
    fn save(&self, key: &StoreKey, refresh_token: &str) -> Result<(), AuthError>;
    /// # Errors
    /// Returns an error if the store cannot be updated.
    fn clear(&self, key: &StoreKey) -> Result<(), AuthError>;
    /// Whether saved tokens survive the process.
    fn persistent(&self) -> bool;
}

/// A store that lives only as long as the process.
#[derive(Default)]
pub struct MemoryStore(Mutex<BTreeMap<StoreKey, String>>);

impl TokenStore for MemoryStore {
    fn load(&self, key: &StoreKey) -> Result<Option<String>, AuthError> {
        Ok(self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned())
    }

    fn save(&self, key: &StoreKey, refresh_token: &str) -> Result<(), AuthError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), refresh_token.to_owned());
        Ok(())
    }

    fn clear(&self, key: &StoreKey) -> Result<(), AuthError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
        Ok(())
    }

    fn persistent(&self) -> bool {
        false
    }
}
