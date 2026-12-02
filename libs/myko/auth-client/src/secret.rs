use std::{fmt, io, path::Path};

use myko_auth::AuthError;

/// Why service credentials supplied by an app's configuration are unusable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigError {
    /// A secret was given without a client ID.
    MissingClientId,
    /// A client ID was given without a secret.
    MissingSecret,
    /// A secret was given both inline and as a file.
    AmbiguousSecret,
    /// The secret is empty.
    EmptySecret,
    /// The secret file could not be read.
    UnreadableSecret(io::ErrorKind),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingClientId => {
                f.write_str("a client secret is configured without a client ID")
            }
            Self::MissingSecret => f.write_str("a client ID is configured without a client secret"),
            Self::AmbiguousSecret => {
                f.write_str("the client secret is configured both inline and as a file")
            }
            Self::EmptySecret => f.write_str("the client secret is empty"),
            Self::UnreadableSecret(kind) => {
                write!(f, "the client secret file is unreadable: {kind}")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<ConfigError> for AuthError {
    fn from(_: ConfigError) -> Self {
        Self::Unavailable
    }
}

/// A client secret. Its `Debug` output is redacted.
#[derive(Clone)]
pub struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([redacted])")
    }
}

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Read a secret file, such as a mounted container secret. Trailing line
    /// breaks are removed.
    ///
    /// # Errors
    /// Returns an error for an unreadable or empty file.
    pub fn from_file(path: &Path) -> Result<Self, ConfigError> {
        let value = std::fs::read_to_string(path)
            .map_err(|error| ConfigError::UnreadableSecret(error.kind()))?;
        let value = value.trim_end_matches(['\r', '\n']);
        if value.is_empty() {
            return Err(ConfigError::EmptySecret);
        }
        Ok(Self(value.to_owned()))
    }

    /// Choose between a secret given inline and one given as a file path, as
    /// apps commonly accept both. Neither yields `None`.
    ///
    /// # Errors
    /// Returns an error when both are given, the inline value is empty, or the
    /// file is unusable.
    pub fn from_sources(
        inline: Option<String>,
        file: Option<&Path>,
    ) -> Result<Option<Self>, ConfigError> {
        match (inline, file) {
            (Some(_), Some(_)) => Err(ConfigError::AmbiguousSecret),
            (Some(value), None) if value.is_empty() => Err(ConfigError::EmptySecret),
            (Some(value), None) => Ok(Some(Self(value))),
            (None, Some(path)) => Self::from_file(path).map(Some),
            (None, None) => Ok(None),
        }
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

/// A confidential OAuth client: its ID and secret.
#[derive(Clone, Debug)]
pub struct ServiceAccount {
    client_id: String,
    secret: Secret,
}

impl ServiceAccount {
    /// # Errors
    /// Returns an error for an empty client ID or secret.
    pub fn new(client_id: impl Into<String>, secret: Secret) -> Result<Self, ConfigError> {
        let client_id = client_id.into();
        if client_id.trim().is_empty() {
            return Err(ConfigError::MissingClientId);
        }
        if secret.0.is_empty() {
            return Err(ConfigError::EmptySecret);
        }
        Ok(Self { client_id, secret })
    }

    /// Accept an account that an app may leave unconfigured: neither part
    /// yields `None`, both yield the account.
    ///
    /// # Errors
    /// Returns an error naming the missing part when only one is given.
    pub fn from_parts(
        client_id: Option<String>,
        secret: Option<Secret>,
    ) -> Result<Option<Self>, ConfigError> {
        match (client_id, secret) {
            (None, None) => Ok(None),
            (Some(_), None) => Err(ConfigError::MissingSecret),
            (None, Some(_)) => Err(ConfigError::MissingClientId),
            (Some(id), Some(secret)) => Self::new(id, secret).map(Some),
        }
    }

    #[must_use]
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub(crate) const fn secret(&self) -> &Secret {
        &self.secret
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

    #[test]
    fn half_configured_accounts_name_the_missing_part() {
        let secret = || Some(Secret::new("s3cret"));
        assert!(matches!(ServiceAccount::from_parts(None, None), Ok(None)));
        assert_eq!(
            ServiceAccount::from_parts(Some("svc".into()), None).err(),
            Some(ConfigError::MissingSecret)
        );
        assert_eq!(
            ServiceAccount::from_parts(None, secret()).err(),
            Some(ConfigError::MissingClientId)
        );
        assert_eq!(
            ServiceAccount::from_parts(Some(" ".into()), secret()).err(),
            Some(ConfigError::MissingClientId)
        );
        let account = ServiceAccount::from_parts(Some("svc".into()), secret());
        assert_eq!(
            account.ok().flatten().map(|a| a.client_id().to_owned()),
            Some("svc".to_owned())
        );
    }

    #[test]
    fn secrets_come_from_exactly_one_source() -> Result {
        let dir = std::env::temp_dir().join(format!("myko-auth-secret-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let file = dir.join("secret");
        std::fs::write(&file, "from-file\r\n")?;

        let read = Secret::from_sources(None, Some(&file))?.ok_or("file secret")?;
        assert_eq!(read.expose(), "from-file");
        let inline = Secret::from_sources(Some("inline".into()), None)?.ok_or("inline secret")?;
        assert_eq!(inline.expose(), "inline");
        assert!(Secret::from_sources(None, None)?.is_none());
        assert_eq!(
            Secret::from_sources(Some("inline".into()), Some(&file)).err(),
            Some(ConfigError::AmbiguousSecret)
        );
        assert_eq!(
            Secret::from_sources(Some(String::new()), None).err(),
            Some(ConfigError::EmptySecret)
        );
        std::fs::write(&file, "\n")?;
        assert_eq!(
            Secret::from_file(&file).err(),
            Some(ConfigError::EmptySecret)
        );
        assert_eq!(
            Secret::from_file(&dir.join("missing")).err(),
            Some(ConfigError::UnreadableSecret(io::ErrorKind::NotFound))
        );
        std::fs::remove_dir_all(&dir)?;
        assert_eq!(format!("{inline:?}"), "Secret([redacted])");
        Ok(())
    }
}
