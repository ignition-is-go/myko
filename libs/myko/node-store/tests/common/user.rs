//! A command that a signed in user calls.
#![allow(clippy::arithmetic_side_effects)]

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use myko::{command::CommandContext, request::RequestContext, server::MykoServerContext};
use myko_auth::{
    AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer, Principal,
    PrincipalKind,
};

struct Allow;
impl Authorizer for Allow {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
}

pub fn session(user: &str) -> AuthSession {
    AuthSession::new(
        AuthenticatedIdentity {
            user_id: Some(user.into()),
            principal: Principal {
                issuer: "test".into(),
                subject: user.into(),
                kind: PrincipalKind::User,
            },
            client_id: None,
            scopes: vec![],
            delegation: vec![],
            claims: serde_json::Value::Null,
            expires_at: SystemTime::now() + Duration::from_hours(1),
        },
        Arc::new(Allow),
    )
}

pub fn command(server: &Arc<MykoServerContext>, user: &str, tx: &str) -> CommandContext {
    let request = RequestContext::from_client(tx.into(), "socket".into(), server.host_id)
        .with_auth(Some(session(user)));
    CommandContext::new("Edit".into(), Arc::new(request), server.clone())
}
