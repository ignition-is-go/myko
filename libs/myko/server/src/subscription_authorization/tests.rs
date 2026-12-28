#![allow(clippy::panic_in_result_fn)]
use super::*;
use futures_util::future::BoxFuture;
use myko::wire::{QueryResponse, ReportResponse, WrappedQuery, WrappedReport, WrappedView};
use myko_auth::{
    AuthenticatedIdentity, Authenticator, Authorizer, Credentials, MykoAuthProvider, Principal,
    PrincipalKind,
};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};

struct Identity;
impl Authenticator for Identity {
    fn authenticate(
        &self,
        _: Credentials,
    ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async {
            Ok(AuthenticatedIdentity {
                user_id: None,
                principal: Principal {
                    issuer: "fixture".into(),
                    subject: "user".into(),
                    kind: PrincipalKind::User,
                },
                client_id: None,
                scopes: vec![],
                delegation: vec![],
                claims: Value::Null,
                expires_at: SystemTime::now()
                    .checked_add(Duration::from_mins(1))
                    .ok_or(AuthError::Unavailable)?,
            })
        })
    }
}
struct Policy(AtomicU64);
impl Authorizer for Policy {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        if self.revision().is_multiple_of(2) {
            Ok(())
        } else {
            Err(AuthError::Forbidden)
        }
    }
    fn revision(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}
fn request(kind: OperationKind, tx: &str) -> MykoMessage {
    let args = serde_json::json!({"tx":tx});
    match kind {
        OperationKind::Query => MykoMessage::Query(WrappedQuery {
            query: args,
            query_id: "Query".into(),
            query_item_type: "Item".into(),
            window: None,
        }),
        OperationKind::View => MykoMessage::View(WrappedView {
            view: args,
            view_id: "View".into(),
            view_item_type: "Item".into(),
            window: None,
            sample_rate: None,
        }),
        _ => MykoMessage::Report(WrappedReport {
            report: args,
            report_id: "Report".into(),
        }),
    }
}
fn response(kind: OperationKind, tx: &str) -> MykoMessage {
    let response = QueryResponse {
        changes: vec![],
        deletes: vec![],
        upserts: vec![],
        sequence: 1,
        tx: tx.into(),
        total_count: None,
        window: None,
    };
    match kind {
        OperationKind::Query => MykoMessage::QueryResponse(response),
        OperationKind::View => MykoMessage::ViewResponse(response),
        _ => MykoMessage::ReportResponse(ReportResponse {
            tx: tx.into(),
            response: serde_json::json!({"private":"queued"}),
        }),
    }
}
#[tokio::test]
async fn queued_query_view_and_report_data_are_blocked_on_permission_loss() -> Result<(), AuthError>
{
    let policy = Arc::new(Policy(AtomicU64::new(0)));
    let session = MykoAuthProvider::new(Arc::new(Identity), policy.clone())
        .with_live_permissions()
        .authenticate(Credentials::default())
        .await?;
    for kind in [
        OperationKind::Query,
        OperationKind::View,
        OperationKind::Report,
    ] {
        policy.0.store(0, Ordering::Release);
        let (cancel, mut cancelled) = mpsc::unbounded_channel();
        let subscriptions = SubscriptionAuthorization::new(cancel);
        let request = request(kind, "queued");
        assert!(subscriptions.register(&request, &session));
        let queued = response(kind, "queued");
        assert!(matches!(
            subscriptions.delivery(&queued, SubscriptionEpoch::default(), &session),
            Delivery::Allow
        ));
        policy.0.store(1, Ordering::Release);
        let Delivery::Error(error) =
            subscriptions.delivery(&queued, SubscriptionEpoch::default(), &session)
        else {
            return Err(AuthError::Unavailable);
        };
        assert!(matches!(
            (kind, error),
            (OperationKind::Query, MykoMessage::QueryError(_))
                | (OperationKind::View, MykoMessage::ViewError(_))
                | (OperationKind::Report, MykoMessage::ReportError(_))
        ));
        assert_eq!(
            cancelled
                .try_recv()
                .map_err(|_| AuthError::Unavailable)?
                .as_ref(),
            "queued"
        );
        assert!(matches!(
            subscriptions.delivery(&queued, SubscriptionEpoch::default(), &session),
            Delivery::Drop
        ));
        policy.0.store(2, Ordering::Release);
        assert!(matches!(
            subscriptions.delivery(&queued, SubscriptionEpoch::default(), &session),
            Delivery::Drop
        ));
        assert!(!subscriptions.register(&request, &session));
        assert!(subscriptions.register(&self::request(kind, "new-request"), &session));
        assert!(matches!(
            subscriptions.delivery(
                &response(kind, "new-request"),
                SubscriptionEpoch::default(),
                &session
            ),
            Delivery::Allow
        ));
        subscriptions.cancel("new-request");
        assert!(!subscriptions.active("new-request"));
        assert!(matches!(
            subscriptions.delivery(
                &response(kind, "new-request"),
                SubscriptionEpoch::default(),
                &session
            ),
            Delivery::Drop
        ));
    }
    session.check()?;
    Ok(())
}

mod revocation {
    use super::*;
    use myko_auth::{
        Access, Capability, EntityAction, EntityScope, ResourceRef, RoleKey, SubjectRef, Who,
    };

    mod project {
        use myko::prelude::*;
        #[myko_item(securable)]
        pub struct SaProject {
            pub name: String,
        }
    }

    /// Reads project `p` while the revision is even, nothing while odd.
    struct RowPolicy(AtomicU64);
    impl Authorizer for RowPolicy {
        fn authorize(
            &self,
            _: &AuthenticatedIdentity,
            _: AuthorizationRequest<'_>,
        ) -> Result<(), AuthError> {
            Ok(())
        }
        fn revision(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
        fn row_access(&self, _: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
            let read = Capability::new(vec![EntityScope {
                entity_type: "SaProject",
                action: EntityAction::Read,
            }]);
            let grants = self.revision().is_multiple_of(2).then(|| {
                (
                    ResourceRef {
                        entity_type: "SaProject",
                        id: "p".into(),
                    },
                    SubjectRef::Principal("user".into()),
                    read,
                )
            });
            Some(Access::compile(
                Who {
                    principal: "user".into(),
                    roles: Arc::from([RoleKey("member".into())]),
                },
                [],
                grants,
            ))
        }
    }

    #[tokio::test]
    async fn frames_built_for_revoked_access_are_not_delivered() -> Result<(), AuthError> {
        let policy = Arc::new(RowPolicy(AtomicU64::new(0)));
        let session = MykoAuthProvider::new(Arc::new(Identity), policy.clone())
            .with_live_permissions()
            .authenticate(Credentials::default())
            .await?;
        let (cancel, _cancelled) = mpsc::unbounded_channel();
        let subscriptions = SubscriptionAuthorization::new(cancel);
        let request = request(OperationKind::Query, "rows");
        assert!(subscriptions.register(&request, &session));
        let queued = response(OperationKind::Query, "rows");
        let first = SubscriptionEpoch::default();
        assert!(matches!(
            subscriptions.delivery(&queued, first, &session),
            Delivery::Allow
        ));

        policy.0.store(1, Ordering::Release);
        // Before the read loop rechecks: the frame was built for the old access.
        assert!(matches!(
            subscriptions.delivery(&queued, first, &session),
            Delivery::Drop
        ));
        let rechecked = subscriptions.recheck(&session);
        assert!(rechecked.errors.is_empty());
        let [rebind] = rechecked.rebinds.as_slice() else {
            return Err(AuthError::Unavailable);
        };
        assert_eq!(rebind.tx.as_ref(), "rows");
        assert!(rebind.epoch > first);
        assert!(matches!(
            subscriptions.delivery(&queued, first, &session),
            Delivery::Drop
        ));
        assert!(matches!(
            subscriptions.delivery(&queued, rebind.epoch, &session),
            Delivery::Allow
        ));
        // Nothing changed since: no second rebind.
        assert!(subscriptions.recheck(&session).rebinds.is_empty());
        Ok(())
    }

    /// A frame is dropped while the right is away, and the right is back
    /// before the read loop looks. The binding has lost a frame, so nothing
    /// more of it goes out and the subscription is bound again.
    #[tokio::test]
    async fn a_binding_that_lost_a_frame_is_made_again() -> Result<(), AuthError> {
        let policy = Arc::new(RowPolicy(AtomicU64::new(0)));
        let session = MykoAuthProvider::new(Arc::new(Identity), policy.clone())
            .with_live_permissions()
            .authenticate(Credentials::default())
            .await?;
        let (cancel, _cancelled) = mpsc::unbounded_channel();
        let subscriptions = SubscriptionAuthorization::new(cancel);
        assert!(subscriptions.register(&request(OperationKind::Query, "rows"), &session));
        let queued = response(OperationKind::Query, "rows");
        let first = SubscriptionEpoch::default();
        policy.0.store(1, Ordering::Release);
        assert!(matches!(
            subscriptions.delivery(&queued, first, &session),
            Delivery::Drop
        ));
        policy.0.store(2, Ordering::Release);
        assert!(matches!(
            subscriptions.delivery(&queued, first, &session),
            Delivery::Drop
        ));
        let rechecked = subscriptions.recheck(&session);
        let [rebind] = rechecked.rebinds.as_slice() else {
            return Err(AuthError::Unavailable);
        };
        assert!(matches!(
            subscriptions.delivery(&queued, rebind.epoch, &session),
            Delivery::Allow
        ));
        assert!(subscriptions.recheck(&session).rebinds.is_empty());
        // What went out is counted for each binding by itself.
        let sent = |tx: &str| subscriptions.next_binding(tx).map(|(_, sent)| sent);
        assert_eq!((sent("rows"), sent("rows")), (Some(1), Some(0)));
        Ok(())
    }

    /// Reads every row while the revision is even, nothing while odd.
    struct AllOrNothing(AtomicU64);
    impl Authorizer for AllOrNothing {
        fn authorize(
            &self,
            _: &AuthenticatedIdentity,
            _: AuthorizationRequest<'_>,
        ) -> Result<(), AuthError> {
            Ok(())
        }
        fn revision(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
        fn row_access(&self, _: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
            if self.revision().is_multiple_of(2) {
                return None;
            }
            RowPolicy(AtomicU64::new(1)).row_access(None)
        }
    }

    /// The answer of a caller that reads everything has no gate. So a frame
    /// can be from while the right was away, when nobody looked meanwhile.
    #[tokio::test]
    async fn a_right_to_everything_that_was_away_unseen_binds_again() -> Result<(), AuthError> {
        let policy = Arc::new(AllOrNothing(AtomicU64::new(0)));
        let session = MykoAuthProvider::new(Arc::new(Identity), policy.clone())
            .with_live_permissions()
            .authenticate(Credentials::default())
            .await?;
        let queued = response(OperationKind::Query, "rows");
        let first = SubscriptionEpoch::default();
        for looked_before in [true, false] {
            policy.0.store(0, Ordering::Release);
            let (cancel, _cancelled) = mpsc::unbounded_channel();
            let subscriptions = SubscriptionAuthorization::new(cancel);
            assert!(subscriptions.register(&request(OperationKind::Query, "rows"), &session));
            if looked_before {
                assert!(matches!(
                    subscriptions.delivery(&queued, first, &session),
                    Delivery::Allow
                ));
            }
            policy.0.store(2, Ordering::Release);
            assert!(matches!(
                subscriptions.delivery(&queued, first, &session),
                Delivery::Drop
            ));
            let rechecked = subscriptions.recheck(&session);
            let [rebind] = rechecked.rebinds.as_slice() else {
                return Err(AuthError::Unavailable);
            };
            assert!(matches!(
                subscriptions.delivery(&queued, rebind.epoch, &session),
                Delivery::Allow
            ));
        }
        Ok(())
    }

    /// Between two revisions in a row there was no other policy.
    #[tokio::test]
    async fn one_edit_binds_nothing_again_for_who_reads_everything() -> Result<(), AuthError> {
        struct Everything(AtomicU64);
        impl Authorizer for Everything {
            fn authorize(
                &self,
                _: &AuthenticatedIdentity,
                _: AuthorizationRequest<'_>,
            ) -> Result<(), AuthError> {
                Ok(())
            }
            fn revision(&self) -> u64 {
                self.0.load(Ordering::Acquire)
            }
        }
        let policy = Arc::new(Everything(AtomicU64::new(0)));
        let session = MykoAuthProvider::new(Arc::new(Identity), policy.clone())
            .with_live_permissions()
            .authenticate(Credentials::default())
            .await?;
        let (cancel, _cancelled) = mpsc::unbounded_channel();
        let subscriptions = SubscriptionAuthorization::new(cancel);
        assert!(subscriptions.register(&request(OperationKind::Query, "rows"), &session));
        for revision in 1..4 {
            policy.0.store(revision, Ordering::Release);
            assert!(subscriptions.recheck(&session).rebinds.is_empty());
        }
        Ok(())
    }

    /// A policy that moves each time a request is judged, this many times.
    struct Moving(AtomicU64);
    impl Authorizer for Moving {
        fn authorize(
            &self,
            _: &AuthenticatedIdentity,
            _: AuthorizationRequest<'_>,
        ) -> Result<(), AuthError> {
            let left = self.0.load(Ordering::Acquire);
            self.0.store(left.saturating_sub(1), Ordering::Release);
            Ok(())
        }
        fn revision(&self) -> u64 {
            u64::MAX.saturating_sub(self.0.load(Ordering::Acquire))
        }
        fn row_access(&self, _: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
            RowPolicy(AtomicU64::new(0)).row_access(None)
        }
    }

    /// Edits that come faster than a subscription is judged end nothing. The
    /// frame is dropped and the subscription is bound again once they stop.
    #[tokio::test]
    async fn a_policy_that_moves_all_the_time_denies_nothing() -> Result<(), AuthError> {
        let policy = Arc::new(Moving(AtomicU64::new(0)));
        let session = MykoAuthProvider::new(Arc::new(Identity), policy.clone())
            .with_live_permissions()
            .authenticate(Credentials::default())
            .await?;
        let (cancel, _cancelled) = mpsc::unbounded_channel();
        let subscriptions = SubscriptionAuthorization::new(cancel);
        assert!(subscriptions.register(&request(OperationKind::Query, "rows"), &session));
        policy.0.store(1000, Ordering::Release);
        let queued = response(OperationKind::Query, "rows");
        assert!(matches!(
            subscriptions.delivery(&queued, SubscriptionEpoch::default(), &session),
            Delivery::Drop
        ));
        let rechecked = subscriptions.recheck(&session);
        assert!(rechecked.errors.is_empty() && rechecked.rebinds.is_empty());
        policy.0.store(0, Ordering::Release);
        let rechecked = subscriptions.recheck(&session);
        assert!(rechecked.errors.is_empty());
        assert_eq!(rechecked.rebinds.len(), 1);
        Ok(())
    }
}
