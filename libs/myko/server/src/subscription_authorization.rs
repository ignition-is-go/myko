//! Connection-local permissions for active and queued subscription output.
use myko::{
    query::{ReadAccess, ReadPartition},
    relationship::AccessTree,
    server::SubscriptionEpoch,
    wire::{MykoMessage, QueryError, ReportError, ViewError},
};
use myko_auth::{AuthError, AuthSession, AuthorizationRequest, OperationKind};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;

struct Subscription {
    kind: OperationKind,
    operation: String,
    arguments: Value,
    /// The request that opened the subscription, to build it again with.
    request: Option<MykoMessage>,
    active: bool,
    revision: Option<u64>,
    /// The row access the current binding's graph was built for.
    bound: Option<ReadPartition>,
    /// The caller's row access as of `revision`.
    current: Option<ReadPartition>,
    /// The policy revision that `current` was last read at.
    read_at: u64,
    epoch: SubscriptionEpoch,
    /// How many responses of the binding in force went to the client.
    delivered: u64,
    /// A response of the binding in force was dropped, so the client lacks
    /// what it said, or can be from while the caller read less. Nothing more
    /// of this binding goes out, and it is built
    /// again also when the rights are back to what they were.
    missed: bool,
}
impl Subscription {
    /// Start the next binding. How many responses of the one before went out
    /// comes back with it.
    fn rebind(&mut self) -> (SubscriptionEpoch, u64) {
        self.bound = self.current;
        self.epoch = self.epoch.next();
        self.missed = false;
        (self.epoch, std::mem::take(&mut self.delivered))
    }
    /// Resolve the rights of the policy in force. `false` when the policy
    /// moved in every try. That denies nothing. The next look decides, and it
    /// comes, since the revision is not the one that was looked at before.
    fn check(&mut self, auth: &AuthSession) -> Result<bool, AuthError> {
        for _ in 0..3 {
            let revision = auth.policy_revision();
            if self.revision == Some(revision) {
                return Ok(true);
            }
            let decision = auth.authorize(AuthorizationRequest::Execute {
                kind: self.kind,
                operation: &self.operation,
                arguments: &self.arguments,
            });
            let current = ReadAccess::of(Some(auth)).partition();
            if revision != auth.policy_revision() {
                continue;
            }
            decision?;
            // The answer of a caller that reads every row has no gate, so its
            // partition does not tell of a policy in between under which the
            // caller read less. A frame can be from then.
            self.missed |= self.current.is_none()
                && current.is_none()
                && revision.abs_diff(self.read_at) > 1
                && AccessTree::registered().protects_anything();
            self.read_at = revision;
            self.revision = Some(revision);
            self.current = current;
            return Ok(true);
        }
        Ok(false)
    }
    fn tombstone(&mut self) {
        self.active = false;
        // Keep only a transaction tombstone, not potentially large arguments.
        self.arguments = Value::Null;
        self.request = None;
    }
    fn error(&self, tx: &str, error: AuthError) -> MykoMessage {
        match self.kind {
            OperationKind::Query => {
                MykoMessage::QueryError(QueryError::new(tx, &self.operation, error.to_string()))
            }
            OperationKind::View => {
                MykoMessage::ViewError(ViewError::new(tx, &self.operation, error.to_string()))
            }
            _ => MykoMessage::ReportError(ReportError::new(tx, &self.operation, error.to_string())),
        }
    }
}

pub struct SubscriptionAuthorization {
    subscriptions: Mutex<HashMap<Arc<str>, Subscription>>,
    cancel: mpsc::UnboundedSender<Arc<str>>,
}
impl SubscriptionAuthorization {
    pub fn new(cancel: mpsc::UnboundedSender<Arc<str>>) -> Self {
        Self {
            subscriptions: Mutex::new(HashMap::new()),
            cancel,
        }
    }
    /// Transactions identify one subscription for the life of the connection.
    /// Tombstones prevent queued or late builds from reviving cancelled data.
    pub fn register(&self, message: &MykoMessage, auth: &AuthSession) -> bool {
        let (kind, operation, arguments) = match message {
            MykoMessage::Query(w) => (OperationKind::Query, w.query_id.as_ref(), &w.query),
            MykoMessage::View(w) => (OperationKind::View, w.view_id.as_ref(), &w.view),
            MykoMessage::Report(w) => (OperationKind::Report, w.report_id.as_str(), &w.report),
            _ => return true,
        };
        let tx = arguments
            .get("tx")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let mut subscriptions = self
            .subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = subscriptions.get(tx) {
            return existing.active
                && existing.kind == kind
                && existing.operation == operation
                && existing.arguments == *arguments;
        }
        let read_at = auth.policy_revision();
        let bound = ReadAccess::of(Some(auth)).partition();
        subscriptions.insert(
            tx.into(),
            Subscription {
                kind,
                operation: operation.into(),
                arguments: arguments.clone(),
                request: Some(message.clone()),
                active: true,
                revision: None,
                bound,
                current: bound,
                read_at,
                epoch: SubscriptionEpoch::default(),
                delivered: 0,
                missed: false,
            },
        );
        true
    }
    pub fn cancel(&self, tx: &str) {
        if let Some(subscription) = self
            .subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(tx)
        {
            subscription.tombstone();
        }
    }
    pub fn active(&self, tx: &str) -> bool {
        self.subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(tx)
            .is_some_and(|subscription| subscription.active)
    }
    /// Re-evaluate every active subscription after the policy revision
    /// moved. A denied subscription is cancelled and reported in `errors`.
    /// One whose row access changed starts a new epoch and is listed in
    /// `rebinds`, to be built again against the caller's new access.
    pub fn recheck(&self, auth: &AuthSession) -> Rechecked {
        let mut subscriptions = self
            .subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut rechecked = Rechecked::default();
        for (tx, subscription) in subscriptions.iter_mut() {
            if !subscription.active {
                continue;
            }
            match subscription.check(auth) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    subscription.tombstone();
                    let _ = self.cancel.send(tx.clone());
                    rechecked.errors.push(subscription.error(tx, error));
                    continue;
                }
            }
            if subscription.current == subscription.bound && !subscription.missed {
                continue;
            }
            let Some(request) = subscription.request.clone() else {
                continue;
            };
            let (epoch, delivered) = subscription.rebind();
            rechecked.rebinds.push(Rebind {
                tx: tx.clone(),
                epoch,
                delivered,
                request,
            });
        }
        drop(subscriptions);
        rechecked
    }
    /// Start the next binding of `tx`, for a caller that builds it again for
    /// another reason than its rights. `None` when `tx` is not followed here.
    pub fn next_binding(&self, tx: &str) -> Option<(SubscriptionEpoch, u64)> {
        self.subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(tx)
            .map(Subscription::rebind)
    }
    /// Runs immediately before network delivery, including queued/sampled output.
    /// Denials replace the first response with a typed error; later output drops.
    pub fn delivery(
        &self,
        message: &MykoMessage,
        epoch: SubscriptionEpoch,
        auth: &AuthSession,
    ) -> Delivery {
        let (tx, kind) = match message {
            MykoMessage::QueryResponse(response) => (response.tx.as_ref(), OperationKind::Query),
            MykoMessage::ViewResponse(response) => (response.tx.as_ref(), OperationKind::View),
            MykoMessage::ReportResponse(response) => (response.tx.as_str(), OperationKind::Report),
            _ => return Delivery::Allow,
        };
        self.delivery_for(tx, kind, epoch, auth)
    }

    /// The delivery decision for one response of subscription `tx`, produced
    /// by binding `epoch`, whatever form the response was encoded in.
    ///
    /// A response is dropped when a later binding replaced the one that
    /// produced it, and while the caller's row access differs from the one
    /// the current binding was built for: until the rebind, its rows may be
    /// rows the caller can no longer read.
    pub fn delivery_for(
        &self,
        tx: &str,
        kind: OperationKind,
        epoch: SubscriptionEpoch,
        auth: &AuthSession,
    ) -> Delivery {
        let mut subscriptions = self
            .subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(subscription) = subscriptions.get_mut(tx) else {
            return Delivery::Drop;
        };
        if !subscription.active || subscription.kind != kind {
            return Delivery::Drop;
        }
        if epoch < subscription.epoch {
            return Delivery::Drop;
        }
        let delivery = match subscription.check(auth) {
            Ok(settled)
                if !settled
                    || subscription.missed
                    || subscription.current != subscription.bound =>
            {
                subscription.missed = true;
                Delivery::Drop
            }
            Ok(_) => {
                subscription.delivered = subscription.delivered.saturating_add(1);
                Delivery::Allow
            }
            Err(error) => {
                subscription.tombstone();
                let _ = self.cancel.send(tx.into());
                Delivery::Error(subscription.error(tx, error))
            }
        };
        drop(subscriptions);
        delivery
    }
}
#[derive(Default)]
pub struct Rechecked {
    pub errors: Vec<MykoMessage>,
    pub rebinds: Vec<Rebind>,
}

/// A subscription to build again, as binding `epoch`, from `request`.
pub struct Rebind {
    pub tx: Arc<str>,
    pub epoch: SubscriptionEpoch,
    /// How many responses of the binding before went to the client. The new
    /// binding sends only what differs when that is all of them.
    pub delivered: u64,
    pub request: MykoMessage,
}

pub enum Delivery {
    Allow,
    Drop,
    Error(MykoMessage),
}

#[cfg(test)]
mod tests;
