//! Host configuration for the superadmin email and user discovery.
use std::{future::Future, pin::Pin, sync::Arc};

use myko_auth::{AuthError, AuthenticatedIdentity, Authenticator, Credentials};

use crate::{PermissionError, PermissionResult, Permissions, engine::normalize_email};

/// The environment variable a host reads its superadmin email from.
pub const SUPERADMIN_EMAIL_ENV: &str = "MYKO_SUPERADMIN_EMAIL";

/// A trusted host-selected email whose verified holder is superadmin.
///
/// It acts as a built-in email rule that is never stored: no command can edit or
/// remove it, and changing it means changing the host configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdminEmail(String);
impl AdminEmail {
    /// # Errors
    /// Rejects blank, malformed, or oversized configuration.
    pub fn new(email: impl Into<String>) -> PermissionResult<Self> {
        let email = email.into();
        if email.len() > 4096 || email.chars().any(char::is_control) {
            return Err(invalid_email());
        }
        normalize_email(&email).map(Self).ok_or_else(invalid_email)
    }

    /// The email in [`SUPERADMIN_EMAIL_ENV`], if set and nonblank.
    /// # Errors
    /// Rejects a value that is not an email address.
    pub fn from_env() -> PermissionResult<Option<Self>> {
        match std::env::var(SUPERADMIN_EMAIL_ENV) {
            Ok(value) if !value.trim().is_empty() => Self::new(value).map(Some),
            _ => Ok(None),
        }
    }

    /// `email` is a verified, normalized address. ASCII case is ignored,
    /// as configured administrator emails always have.
    pub(crate) fn matches_email(&self, email: &str) -> bool {
        email.eq_ignore_ascii_case(&self.0)
    }
}

fn invalid_email() -> PermissionError {
    PermissionError::Invalid("superadmin email must be an email address".into())
}

/// Adds optional user discovery to an authenticator.
/// The wrapped authenticator must produce trusted, verified identity claims.
pub struct PermissionAuthenticator {
    inner: Arc<dyn Authenticator>,
    permissions: Permissions,
    discover_users: bool,
}
impl PermissionAuthenticator {
    pub fn new(inner: Arc<dyn Authenticator>, permissions: Permissions) -> Self {
        Self {
            inner,
            permissions,
            discover_users: false,
        }
    }

    /// Record verified user identities in an initialized authority without granting
    /// roles or re-enabling existing principals. Services and delegated identities are skipped.
    #[must_use]
    pub const fn with_user_discovery(mut self) -> Self {
        self.discover_users = true;
        self
    }

    /// Make the verified holder of `email` superadmin. Nothing is persisted.
    #[must_use]
    pub fn with_admin_email(self, email: AdminEmail) -> Self {
        self.permissions.set_superadmin_email(Some(email));
        self
    }
}
impl PermissionAuthenticator {
    /// Check liveness of an identity `inner` produced, then reconcile it.
    fn admit(&self, identity: AuthenticatedIdentity) -> Result<AuthenticatedIdentity, AuthError> {
        if identity.expires_at <= std::time::SystemTime::now() {
            return Err(AuthError::Expired);
        }
        self.inner.validate_identity(&identity)?;
        if self.discover_users {
            self.permissions
                .register_identity(&identity)
                .map_err(|_| AuthError::Unavailable)?;
        }
        Ok(identity)
    }
}
impl Authenticator for PermissionAuthenticator {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> Pin<Box<dyn Future<Output = Result<AuthenticatedIdentity, AuthError>> + Send + '_>> {
        Box::pin(async move { self.admit(self.inner.authenticate(credentials).await?) })
    }
    fn authenticate_for<'a>(
        &'a self,
        credentials: Credentials,
        audience: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<AuthenticatedIdentity, AuthError>> + Send + 'a>> {
        Box::pin(
            async move { self.admit(self.inner.authenticate_for(credentials, audience).await?) },
        )
    }
    fn validate_identity(&self, identity: &AuthenticatedIdentity) -> Result<(), AuthError> {
        self.inner.validate_identity(identity)
    }
    fn restore_identity<'a>(
        &'a self,
        identity: &'a AuthenticatedIdentity,
    ) -> Pin<Box<dyn Future<Output = Result<(), AuthError>> + Send + 'a>> {
        self.inner.restore_identity(identity)
    }
}

#[cfg(test)]
mod tests;
