//! Host-configured OAuth protected-resource discovery for MCP HTTP clients.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use url::{Host, Url};

use crate::AuthError;

pub mod server;
pub mod store;
pub use server::{AuthorizationInfo, OAuthFlowOperation, OAuthFlowReply, OAuthServer};
pub use store::{
    OAuthChange, OAuthRecord, OAuthRecordKind, OAuthRestore, OAuthStore, OAuthStoreError,
};

/// Compute an S256 challenge from an RFC 7636 verifier.
/// # Errors
/// Rejects malformed or insufficiently long verifiers.
pub fn pkce_challenge(verifier: &str) -> Result<String, AuthError> {
    if !(43..=128).contains(&verifier.len())
        || !verifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte))
    {
        return Err(AuthError::Unauthenticated);
    }
    Ok(URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())))
}

/// The MCP endpoint's path unless the server configures another.
pub const DEFAULT_MCP_PATH: &str = "/myko/mcp";

/// Where an origin's own protected-resource metadata is served (RFC 9728).
pub const ROOT_METADATA_PATH: &str = "/.well-known/oauth-protected-resource";

/// Discovery metadata only. The authenticator must validate resource-bound tokens.
#[derive(Clone, Debug)]
pub struct OAuthResource {
    resource: String,
    authorization_servers: Vec<String>,
    scopes: Vec<String>,
    required_scopes: Vec<String>,
    metadata_url: String,
    metadata_path: String,
    unauthenticated_hint: Map<String, Value>,
}
fn endpoint(value: &str) -> Result<Url, AuthError> {
    let url = Url::parse(value).map_err(|_| AuthError::Unavailable)?;
    let loopback = match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if value.len() > 4096
        || value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
        || url.host().is_none()
        || !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(AuthError::Unavailable);
    }
    Ok(url)
}
impl OAuthResource {
    /// # Errors
    /// Rejects invalid URLs, non-loopback HTTP, or missing authorization servers.
    pub fn new(
        resource: impl Into<String>,
        authorization_servers: Vec<String>,
    ) -> Result<Self, AuthError> {
        let resource = resource.into();
        let mut url = endpoint(&resource)?;
        if authorization_servers.is_empty() || authorization_servers.len() > 16 {
            return Err(AuthError::Unavailable);
        }
        for issuer in &authorization_servers {
            endpoint(issuer)?;
        }
        let metadata_path = format!("{ROOT_METADATA_PATH}{}", url.path().trim_end_matches('/'));
        url.set_path(&metadata_path);
        Ok(Self {
            resource,
            authorization_servers,
            scopes: Vec::new(),
            required_scopes: Vec::new(),
            metadata_url: url.into(),
            metadata_path,
            unauthenticated_hint: Map::new(),
        })
    }
    /// The resource served at `path` on this resource's origin, with the same
    /// authorization servers, scopes and `401` hint. `path` replaces any path
    /// this resource has, because a server serves each endpoint at an absolute
    /// path on its origin.
    /// # Errors
    /// Rejects a `path` that does not start with `/` or does not form a valid
    /// resource URL.
    pub fn at_path(&self, path: &str) -> Result<Self, AuthError> {
        if !path.starts_with('/') {
            return Err(AuthError::Unavailable);
        }
        let origin = Url::parse(&self.resource)
            .map_err(|_| AuthError::Unavailable)?
            .origin()
            .ascii_serialization();
        let mut at = Self::new(
            format!("{origin}{path}"),
            self.authorization_servers.clone(),
        )?;
        at.scopes.clone_from(&self.scopes);
        at.required_scopes.clone_from(&self.required_scopes);
        at.unauthenticated_hint
            .clone_from(&self.unauthenticated_hint);
        Ok(at)
    }

    /// Advertise `scopes` in the metadata and the `401` challenge. Clients
    /// request them; tokens without them are still admitted.
    /// # Errors
    /// Rejects invalid OAuth scope tokens or an oversized challenge.
    pub fn with_scopes(mut self, scopes: Vec<String>) -> Result<Self, AuthError> {
        self.scopes = scopes;
        self.validated()
    }

    /// Require MCP bearer tokens to carry every scope in `scopes`, which are
    /// also advertised. A token lacking one is refused with `403` and an
    /// [`insufficient_scope_challenge`](Self::insufficient_scope_challenge),
    /// so the client can ask the authorization server for them.
    /// # Errors
    /// Rejects invalid OAuth scope tokens or an oversized challenge.
    pub fn with_required_scopes(mut self, scopes: Vec<String>) -> Result<Self, AuthError> {
        self.required_scopes = scopes;
        self.validated()
    }

    /// Add `hint` to the JSON body of every `401` the MCP endpoint returns,
    /// beside `error` and `error_description`, which it cannot replace. Use it
    /// to tell clients that cannot follow the challenge, such as agents with
    /// no browser, how else to obtain a token. `403` and `503` bodies never
    /// carry it.
    #[must_use]
    pub fn with_unauthenticated_hint(mut self, hint: Map<String, Value>) -> Self {
        self.unauthenticated_hint = hint;
        self
    }

    /// Fields added to `401` bodies; see
    /// [`with_unauthenticated_hint`](Self::with_unauthenticated_hint).
    #[must_use]
    pub const fn unauthenticated_hint(&self) -> &Map<String, Value> {
        &self.unauthenticated_hint
    }

    fn validated(self) -> Result<Self, AuthError> {
        let advertised = self.advertised();
        if advertised.iter().any(|scope| {
            scope.is_empty()
                || !scope
                    .bytes()
                    .all(|b| b == 0x21 || (0x23..=0x5b).contains(&b) || (0x5d..=0x7e).contains(&b))
        }) || advertised
            .iter()
            .map(|scope| scope.len())
            .sum::<usize>()
            .saturating_add(advertised.len())
            > 4096
        {
            return Err(AuthError::Unavailable);
        }
        Ok(self)
    }

    /// Advertised scopes, then required scopes not already advertised.
    fn advertised(&self) -> Vec<&str> {
        let mut scopes: Vec<&str> = self.scopes.iter().map(String::as_str).collect();
        for scope in &self.required_scopes {
            if !scopes.contains(&scope.as_str()) {
                scopes.push(scope);
            }
        }
        scopes
    }

    #[must_use]
    pub fn required_scopes(&self) -> &[String] {
        &self.required_scopes
    }

    /// Whether `granted` includes every required scope.
    #[must_use]
    pub fn admits_scopes(&self, granted: &[String]) -> bool {
        self.required_scopes
            .iter()
            .all(|required| granted.contains(required))
    }
    #[must_use]
    pub fn resource(&self) -> &str {
        &self.resource
    }
    #[must_use]
    pub fn authorization_servers(&self) -> &[String] {
        &self.authorization_servers
    }
    #[must_use]
    pub fn metadata_path(&self) -> &str {
        &self.metadata_path
    }
    #[must_use]
    pub fn metadata(&self) -> Value {
        let mut value =
            json!({"resource":self.resource, "authorization_servers":self.authorization_servers});
        let scopes = self.advertised();
        if !scopes.is_empty()
            && let Some(object) = value.as_object_mut()
        {
            object.insert("scopes_supported".into(), json!(scopes));
        }
        value
    }
    #[must_use]
    pub fn challenge(&self) -> String {
        let mut header = format!("Bearer resource_metadata=\"{}\"", self.metadata_url);
        let scopes = self.advertised();
        if !scopes.is_empty() {
            header.push_str(", scope=\"");
            header.push_str(&scopes.join(" "));
            header.push('"');
        }
        header
    }

    /// The RFC 6750 `403` challenge for a token without every required scope,
    /// naming the scopes to request, as the MCP authorization specification's
    /// scope step-up expects.
    #[must_use]
    pub fn insufficient_scope_challenge(&self) -> String {
        format!(
            "Bearer error=\"insufficient_scope\", scope=\"{}\", resource_metadata=\"{}\"",
            self.required_scopes.join(" "),
            self.metadata_url
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[allow(
        clippy::panic_in_result_fn,
        reason = "assertions describe discovery contract failures"
    )]
    fn discovery_uses_resource_path_and_rejects_unsafe_configuration() -> Result<(), AuthError> {
        let resource = OAuthResource::new(
            "https://api.example/myko/mcp",
            vec!["https://login.example/".into()],
        )?
        .with_scopes(vec!["mcp:use".into()])?;
        assert_eq!(
            resource.metadata_path(),
            "/.well-known/oauth-protected-resource/myko/mcp"
        );
        assert_eq!(
            resource.metadata().get("resource"),
            Some(&json!("https://api.example/myko/mcp"))
        );
        assert_eq!(
            resource.challenge(),
            "Bearer resource_metadata=\"https://api.example/.well-known/oauth-protected-resource/myko/mcp\", scope=\"mcp:use\""
        );
        for url in [
            "http://remote.example/mcp",
            "https://u:p@example/mcp",
            "https://example/mcp?q=1",
            "https://example/mcp#x",
        ] {
            assert!(OAuthResource::new(url, vec!["https://login.example".into()]).is_err());
        }
        assert!(
            OAuthResource::new(
                "http://127.0.0.1:5155/myko/mcp",
                vec!["http://[::1]:8000/".into()]
            )
            .is_ok()
        );
        assert!(
            resource
                .clone()
                .with_scopes(vec!["bad\"\r\n".into()])
                .is_err()
        );
        assert!(
            resource
                .clone()
                .with_required_scopes(vec!["bad\"".into()])
                .is_err()
        );

        let required = resource.with_required_scopes(vec!["mcp:use".into(), "email".into()])?;
        assert_eq!(
            required.metadata().get("scopes_supported"),
            Some(&json!(["mcp:use", "email"]))
        );
        assert_eq!(
            required.insufficient_scope_challenge(),
            "Bearer error=\"insufficient_scope\", scope=\"mcp:use email\", \
             resource_metadata=\"https://api.example/.well-known/oauth-protected-resource/myko/mcp\""
        );
        assert!(required.admits_scopes(&["email".into(), "mcp:use".into(), "x".into()]));
        assert!(!required.admits_scopes(&["mcp:use".into()]));
        Ok(())
    }

    #[test]
    fn at_path_replaces_the_resource_path_on_the_same_origin() {
        let servers = vec!["https://login.example/".to_owned()];
        for resource in [
            "https://api.example",
            "https://api.example/myko/mcp",
            "https://api.example/other",
        ] {
            let derived = OAuthResource::new(resource, servers.clone())
                .and_then(|api| api.at_path("/myko/mcp"))
                .map(|mcp| mcp.resource().to_owned());
            assert_eq!(
                derived.as_deref(),
                Ok("https://api.example/myko/mcp"),
                "{resource}"
            );
        }
    }
}
