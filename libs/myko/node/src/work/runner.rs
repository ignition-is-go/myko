//! Does one kind of work on one node: watches the list, the offers and the
//! claims, and claims and does each item when this node's turn comes.
//!
//! Nothing polls. A change to a row, an offer or a claim wakes the runner
//! with that change alone, and the only timer is the wait for the next turn.

use std::{
    marker::PhantomData,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use hyphae::MapDiff;
use myko::{
    AnchorOf, ApplicationHost, CommandHandler, MykoCommand, MykoCommandContract, RowOf, Work,
    WorkRow, view::TypedViewCellMap,
};
use myko_federation::{Candidate, Node as FederationNode, entry::EntityRef};
use myko_items::MykoItem;
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::Instant,
};

use super::{
    ClaimWork, WorkClaim, WorkOffer,
    board::{Board, Holder, Outcome, Row, Signal, Start, WorkPace},
    claim_id,
};
use crate::NodeError;

/// Why an item could not be done here. The node leaves the item to the next
/// in line.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct WorkError(String);

impl WorkError {
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self(reason.into())
    }
}

/// What the work for one item may read: the entities this node holds.
pub struct WorkContext<'a> {
    node: &'a FederationNode,
    resource: &'a str,
}

impl WorkContext<'_> {
    /// The resource this node claimed the item with.
    #[must_use]
    pub const fn resource(&self) -> &str {
        self.resource
    }

    /// Reads one entity this node holds by id.
    ///
    /// # Errors
    ///
    /// Returns an error if the entity's value does not decode as `T`.
    pub fn get<T: MykoItem>(&self, id: &T::Id) -> Result<Option<Arc<T>>, WorkError> {
        self.node
            .entity::<T>(id)
            .map_err(|error| WorkError::new(error.to_string()))
    }

    /// The node doing the work, for reads [`Self::get`] does not cover.
    #[must_use]
    pub const fn node(&self) -> &FederationNode {
        self.node
    }
}

/// How this node's attempts at one kind of work ended so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WorkTally {
    /// Results this node saved.
    pub saved: u64,
    /// Results this node made and threw away because the item had left the
    /// list by the time they were ready.
    pub dropped: u64,
    /// Attempts that failed here.
    pub failed: u64,
}

#[derive(Default)]
struct Counters {
    saved: AtomicU64,
    dropped: AtomicU64,
    failed: AtomicU64,
}

impl Counters {
    fn count(&self, outcome: &Outcome) {
        let counter = match outcome {
            Outcome::Saved => &self.saved,
            Outcome::Dropped => &self.dropped,
            Outcome::Failed(_) => &self.failed,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether the node the runner works for is still up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Life {
    Running,
    Stopped,
}

/// One kind of work running on a node.
pub struct WorkRunner {
    turns: JoinHandle<()>,
    life: watch::Sender<Life>,
    counters: Arc<Counters>,
}

impl WorkRunner {
    pub fn tally(&self) -> WorkTally {
        WorkTally {
            saved: self.counters.saved.load(Ordering::Relaxed),
            dropped: self.counters.dropped.load(Ordering::Relaxed),
            failed: self.counters.failed.load(Ordering::Relaxed),
        }
    }

    /// Stops taking items up. An attempt already running finishes its work
    /// and saves nothing.
    pub async fn shutdown(self) {
        self.life.send_replace(Life::Stopped);
        self.turns.abort();
        let _stopped = self.turns.await;
    }
}

/// What every attempt at one kind of work needs.
struct Shop<W: Work, C, F> {
    node: FederationNode,
    application: ApplicationHost,
    list: TypedViewCellMap<RowOf<W>>,
    work: F,
    life: watch::Receiver<Life>,
    command: PhantomData<fn() -> C>,
}

impl<W, C, F> Shop<W, C, F>
where
    W: Work,
    C: CommandHandler + MykoCommand + MykoCommandContract<Output = C::Result>,
    F: Fn(Arc<W::Item>, &WorkContext<'_>) -> Result<C, WorkError>,
{
    fn running(&self) -> bool {
        *self.life.borrow() == Life::Running
    }

    /// Claims an item, does the work, and saves the result if the item is
    /// still on the list when the result is ready.
    fn attempt(&self, start: &Start) -> Outcome {
        if !self.running() {
            return Outcome::Dropped;
        }
        let claim = ClaimWork {
            work: W::TYPE,
            item: EntityRef::new(W::Item::TYPE_NAME, Arc::clone(&start.item)),
            resource: Arc::clone(&start.resource),
        };
        if let Err(error) = self.application.exec_command(claim) {
            return Outcome::Failed(format!("the claim was not saved: {error}"));
        }
        let id = <W::Item as MykoItem>::Id::from(start.item.to_string());
        let item = match self.node.entity::<W::Item>(&id) {
            Ok(Some(item)) => item,
            Ok(None) => return Outcome::Failed("this node does not hold the item".to_owned()),
            Err(error) => return Outcome::Failed(error.to_string()),
        };
        let context = WorkContext {
            node: &self.node,
            resource: &start.resource,
        };
        let command = match (self.work)(item, &context) {
            Ok(command) => command,
            Err(error) => return Outcome::Failed(error.to_string()),
        };
        // NOTE(ts): read from the list itself, not from what the runner has
        // been told so far, so a result that arrived a moment ago counts.
        let wanted = start
            .rows
            .iter()
            .any(|row| self.list.get_value(row).is_some());
        if !wanted || !self.running() {
            return Outcome::Dropped;
        }
        match self.application.exec_command(command) {
            Ok(_) => Outcome::Saved,
            Err(error) => Outcome::Failed(format!("the result was not saved: {error}")),
        }
    }
}

/// Calls `visit` with the value each changed row had and has.
fn each_change<K, V>(diff: &MapDiff<K, V>, visit: &mut impl FnMut(Option<&V>, Option<&V>)) {
    match diff {
        MapDiff::Initial { entries } => entries
            .iter()
            .for_each(|(_, value)| visit(None, Some(value))),
        MapDiff::Insert { value, .. } => visit(None, Some(value)),
        MapDiff::Remove { old_value, .. } => visit(Some(old_value), None),
        MapDiff::Update {
            old_value,
            new_value,
            ..
        } => visit(Some(old_value), Some(new_value)),
        MapDiff::Batch { changes } => changes.iter().for_each(|change| each_change(change, visit)),
    }
}

fn row_of<W: Work>(key: &Arc<str>, row: &RowOf<W>) -> Row {
    Row {
        key: Arc::clone(key),
        anchor: Arc::from(row.anchor().as_ref()),
        item: Arc::from(row.item().as_ref()),
    }
}

fn offer_of<W: Work>(offer: &WorkOffer) -> Option<&WorkOffer> {
    (offer.work == W::TYPE && offer.anchor.ty == <AnchorOf<W> as MykoItem>::TYPE_NAME)
        .then_some(offer)
}

fn claim_of<W: Work>(claim: &WorkClaim) -> Option<&WorkClaim> {
    (claim.work == W::TYPE && claim.item.ty == W::Item::TYPE_NAME).then_some(claim)
}

fn holder(claim: &WorkClaim) -> Holder {
    Holder {
        node: claim.node,
        resource: Arc::clone(&claim.resource),
    }
}

/// Starts doing work of type `W` on a node, at `pace`, with `work` making the
/// command that saves each item's result.
pub fn start<W, C, F>(
    node: &FederationNode,
    application: &ApplicationHost,
    pace: WorkPace,
    work: F,
) -> Result<WorkRunner, NodeError>
where
    W: Work,
    C: CommandHandler + MykoCommand + MykoCommandContract<Output = C::Result> + Send + 'static,
    F: Fn(Arc<W::Item>, &WorkContext<'_>) -> Result<C, WorkError> + Send + Sync + 'static,
{
    let list = application
        .watch_view(&W::List::default())
        .map_err(NodeError::State)?;
    let offers = node.entities::<WorkOffer>()?;
    let claims = node.entities::<WorkClaim>()?;
    let (signals, told) = mpsc::unbounded_channel::<Signal>();
    // NOTE(ts): offers are told first, so the rows the list already holds are
    // placed in lines that are already complete.
    let subscriptions = {
        let (of_offers, of_claims, of_rows) = (signals.clone(), signals.clone(), signals.clone());
        [
            offers.subscribe_diffs(move |diff| tell_offers::<W>(diff, &of_offers)),
            claims.subscribe_diffs(move |diff| tell_claims::<W>(diff, &of_claims)),
            list.subscribe_diffs(move |diff| tell_rows::<W>(diff, &claims, &of_rows)),
        ]
    };

    let (life, alive) = watch::channel(Life::Running);
    let counters = Arc::new(Counters::default());
    let shop = Arc::new(Shop::<W, C, F> {
        node: node.clone(),
        application: application.clone(),
        list,
        work,
        life: alive,
        command: PhantomData,
    });
    let board = Board::new(node.node_id(), pace);
    let counted = Arc::clone(&counters);
    let turns = tokio::spawn(async move {
        let _subscriptions = subscriptions;
        take_turns(board, &shop, told, &signals, &counted).await;
    });
    Ok(WorkRunner {
        turns,
        life,
        counters,
    })
}

/// Starts each item when its turn comes, for as long as the node is told
/// things.
async fn take_turns<W, C, F>(
    mut board: Board,
    shop: &Arc<Shop<W, C, F>>,
    mut told: mpsc::UnboundedReceiver<Signal>,
    signals: &mpsc::UnboundedSender<Signal>,
    counters: &Counters,
) where
    W: Work,
    C: CommandHandler + MykoCommand + MykoCommandContract<Output = C::Result> + Send + 'static,
    F: Fn(Arc<W::Item>, &WorkContext<'_>) -> Result<C, WorkError> + Send + Sync + 'static,
{
    loop {
        for start in board.start(Instant::now()) {
            let (shop, signals) = (Arc::clone(shop), signals.clone());
            tokio::spawn(async move {
                let item = Arc::clone(&start.item);
                let outcome = tokio::task::spawn_blocking(move || shop.attempt(&start))
                    .await
                    .unwrap_or_else(|error| Outcome::Failed(error.to_string()));
                let _gone = signals.send(Signal::Finished { item, outcome });
            });
        }
        let next_due = board.next_due();
        let turn_comes = async {
            match next_due {
                Some(due) => tokio::time::sleep_until(due).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            signal = told.recv() => {
                let Some(mut signal) = signal else { break };
                let now = Instant::now();
                loop {
                    if let Signal::Finished { item, outcome } = &signal {
                        counters.count(outcome);
                        if let Outcome::Failed(reason) = outcome {
                            tracing::warn!(work = %W::TYPE, %item, %reason, "work failed on this node");
                        }
                    }
                    board.tell(signal, now);
                    match told.try_recv() {
                        Ok(more) => signal = more,
                        Err(_) => break,
                    }
                }
            }
            () = turn_comes => {}
        }
    }
}

// NOTE(ts): in the three functions below a send fails only once the runner is
// gone, when there is nobody left to tell.

/// Tells the runner which offers for this work a change added and took away.
fn tell_offers<W: Work>(
    diff: &MapDiff<Arc<str>, Arc<WorkOffer>>,
    signals: &mpsc::UnboundedSender<Signal>,
) {
    each_change(diff, &mut |old, new| {
        let (old, new) = (
            old.and_then(|offer| offer_of::<W>(offer)),
            new.and_then(|offer| offer_of::<W>(offer)),
        );
        if let Some(old) = old
            && new.is_none_or(|new| new.anchor != old.anchor)
        {
            let _gone = signals.send(Signal::Withdrawn {
                id: Arc::from(old.id.as_ref()),
                anchor: Arc::clone(&old.anchor.id),
            });
        }
        if let Some(new) = new {
            let _gone = signals.send(Signal::Offered {
                id: Arc::from(new.id.as_ref()),
                anchor: Arc::clone(&new.anchor.id),
                candidate: Candidate {
                    node: new.node,
                    resource: Arc::clone(&new.resource),
                    cost: new.cost,
                },
            });
        }
    });
}

/// Tells the runner which claims for this work a change made and took back.
fn tell_claims<W: Work>(
    diff: &MapDiff<Arc<str>, Arc<WorkClaim>>,
    signals: &mpsc::UnboundedSender<Signal>,
) {
    each_change(diff, &mut |old, new| {
        let signal = match (
            old.and_then(|claim| claim_of::<W>(claim)),
            new.and_then(|claim| claim_of::<W>(claim)),
        ) {
            (_, Some(claim)) => Signal::Claimed {
                item: Arc::clone(&claim.item.id),
                holder: holder(claim),
            },
            (Some(claim), None) => Signal::Released {
                item: Arc::clone(&claim.item.id),
            },
            (None, None) => return,
        };
        let _gone = signals.send(signal);
    });
}

/// Tells the runner which rows a change to the list added and took away.
fn tell_rows<W: Work>(
    diff: &MapDiff<Arc<str>, Arc<RowOf<W>>>,
    claims: &hyphae::CellMap<Arc<str>, Arc<WorkClaim>, hyphae::CellImmutable>,
    signals: &mpsc::UnboundedSender<Signal>,
) {
    let listed = |key: &Arc<str>, row: &Arc<RowOf<W>>| {
        let row = row_of::<W>(key, row);
        let claim = claim_id(
            &W::TYPE,
            &EntityRef::new(W::Item::TYPE_NAME, Arc::clone(&row.item)),
        )
        .ok()
        .and_then(|id| claims.get_value(&Arc::from(id.as_ref())))
        .map(|claim| holder(&claim));
        let _gone = signals.send(Signal::Listed { row, claim });
    };
    let unlisted = |key: &Arc<str>, row: &Arc<RowOf<W>>| {
        let _gone = signals.send(Signal::Unlisted(row_of::<W>(key, row)));
    };
    match diff {
        MapDiff::Initial { entries } => entries.iter().for_each(|(key, row)| listed(key, row)),
        MapDiff::Insert { key, value } => listed(key, value),
        MapDiff::Remove { key, old_value } => unlisted(key, old_value),
        MapDiff::Update {
            key,
            old_value,
            new_value,
        } => {
            unlisted(key, old_value);
            listed(key, new_value);
        }
        MapDiff::Batch { changes } => changes
            .iter()
            .for_each(|change| tell_rows::<W>(change, claims, signals)),
    }
}
