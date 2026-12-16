use std::{collections::BTreeSet, sync::Arc};

use crate::{
    Access, AuthError, AuthenticatedIdentity, AuthorizationRequest, Authorizer, PrincipalKind,
};

/// The OAuth clients allowed to call an app as service principals.
///
/// An external authorization server can issue client-credentials tokens for
/// the app's API to any client it knows. This list admits only the named ones.
#[derive(Clone, Debug, Default)]
pub struct ServiceClients(Arc<BTreeSet<String>>);

impl ServiceClients {
    pub fn allow<I, S>(client_ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self(Arc::new(client_ids.into_iter().map(Into::into).collect()))
    }

    /// No service principal is admitted.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn allows(&self, client_id: &str) -> bool {
        self.0.contains(client_id)
    }

    /// Wrap an authorizer so that service principals whose client is not
    /// listed are denied before `inner` sees the request.
    /// User and agent principals and anonymous callers go straight to `inner`.
    pub fn guard<A: Authorizer>(&self, inner: A) -> impl Authorizer + use<A> {
        Guard {
            clients: self.clone(),
            inner,
        }
    }
}

struct Guard<A> {
    clients: ServiceClients,
    inner: A,
}

impl<A: Authorizer> Authorizer for Guard<A> {
    fn authorize(
        &self,
        identity: &AuthenticatedIdentity,
        request: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        if identity.principal.kind == PrincipalKind::Service
            && !identity
                .client_id
                .as_deref()
                .is_some_and(|id| self.clients.allows(id))
        {
            return Err(AuthError::Forbidden);
        }
        self.inner.authorize(identity, request)
    }

    fn authorize_anonymous(&self, request: AuthorizationRequest<'_>) -> Result<(), AuthError> {
        self.inner.authorize_anonymous(request)
    }

    fn revision(&self) -> u64 {
        self.inner.revision()
    }

    fn session_revision(&self, identity: Option<&AuthenticatedIdentity>) -> u64 {
        self.inner.session_revision(identity)
    }

    fn inspects_proposed_events(&self) -> bool {
        self.inner.inspects_proposed_events()
    }

    fn row_access(&self, identity: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        self.inner.row_access(identity)
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::{OperationKind, Principal};

    struct AllowAll;
    impl Authorizer for AllowAll {
        fn authorize(
            &self,
            _identity: &AuthenticatedIdentity,
            _request: AuthorizationRequest<'_>,
        ) -> Result<(), AuthError> {
            Ok(())
        }
    }

    fn identity(kind: PrincipalKind, client_id: Option<&str>) -> AuthenticatedIdentity {
        AuthenticatedIdentity {
            user_id: None,
            principal: Principal {
                issuer: "https://issuer.example/".into(),
                subject: "subject".into(),
                kind,
            },
            client_id: client_id.map(str::to_owned),
            scopes: Vec::new(),
            delegation: Vec::new(),
            claims: serde_json::Value::Null,
            expires_at: SystemTime::now(),
        }
    }

    const REQUEST: AuthorizationRequest<'static> = AuthorizationRequest::Discover {
        kind: OperationKind::Query,
        operation: "GetAllThings",
    };

    #[test]
    fn only_listed_service_clients_reach_the_app_authorizer() {
        let authorizer = ServiceClients::allow(["asset-store"]).guard(AllowAll);
        let decide = |kind, client| authorizer.authorize(&identity(kind, client), REQUEST);
        assert_eq!(decide(PrincipalKind::Service, Some("asset-store")), Ok(()));
        assert_eq!(
            decide(PrincipalKind::Service, Some("stranger")),
            Err(AuthError::Forbidden)
        );
        assert_eq!(
            decide(PrincipalKind::Service, None),
            Err(AuthError::Forbidden)
        );
        assert_eq!(decide(PrincipalKind::User, Some("stranger")), Ok(()));
        assert_eq!(
            ServiceClients::none().guard(AllowAll).authorize(
                &identity(PrincipalKind::Service, Some("asset-store")),
                REQUEST
            ),
            Err(AuthError::Forbidden)
        );
    }
}
