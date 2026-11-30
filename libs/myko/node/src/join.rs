//! What a node hears from callers about joining a principal, and how it
//! answers.
//!
//! A node that acts for nobody asks to join by watching its own slip on the
//! nodes it links, and says so to each of them. A node that vouched for
//! another says so to it while following that node's slip. The node called
//! keeps what it was told as a [`JoinNotice`]: a claim nobody signed, shown as
//! one. Hearing it gives the caller nothing: the gate answers the walk the
//! notice came with exactly as it would without it, and a notice is never
//! read as a slip. Only an answer from this node acts on it, by linking the
//! caller and, for a vouch, asking for the slip.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, PoisonError},
};

use myko::{
    CommandContext, CommandError, CommandHandler,
    entities::{
        node::NodeKey,
        principal::{LocalNodeKey, PrincipalId},
    },
    myko_command, myko_item,
};
use myko_federation::{Introduction, LogPosition, PermissionRole, PresentedSlip, Says};
use myko_iroh::NativePeerReference;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::{
    describe::node_key,
    peer_id,
    principal::slip_walk,
    walks::{LinkedPeer, LinkedPeerId, WatchedWalk, WatchedWalkId, settle},
};

/// What a caller said it wants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(myko_items::schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(crate = "myko_items::schemars"))]
#[serde(rename_all = "snake_case")]
pub enum Heard {
    /// It acts for nobody and asks this node to vouch for it.
    AsksToJoin,
    /// It says it acts for `principal`, for everything, and wrote this node a
    /// slip for it at `at` in its own journal.
    Vouched {
        principal: PrincipalId,
        at: LogPosition,
    },
}

/// How this node answered a notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(myko_items::schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(crate = "myko_items::schemars"))]
#[serde(rename_all = "snake_case")]
pub enum NoticeAnswer {
    Open,
    /// This node linked the caller and, for a vouch, asked for its slip.
    Accepted,
    /// Not this node's: it stays answered until the caller says something
    /// new, such as a vouch written again.
    Declined,
}

/// What one caller last told this node about joining. Its id is the caller's
/// key, which the transport proved; everything else is the caller's claim.
///
/// It is this node's own record: no edge leads to it, so no walk copies it.
#[myko_item(filters = false, deletes = false)]
#[derive(Eq)]
pub struct JoinNotice {
    /// How to reach the caller. Its endpoint is the caller's key.
    pub reference: NativePeerReference,
    pub name: String,
    pub hostname: Option<String>,
    /// What the caller says its principal is called.
    pub principal_name: Option<String>,
    pub heard: Heard,
    pub answer: NoticeAnswer,
}

impl JoinNotice {
    #[must_use]
    pub fn node(&self) -> NodeKey {
        NodeKey::from(self.id.as_ref())
    }
}

/// Keeps what a caller said. A vouch is kept only while this node acts for
/// nobody.
#[myko_command]
pub struct HearJoinNotice {
    pub node: NodeKey,
    pub reference: NativePeerReference,
    pub name: String,
    pub hostname: Option<String>,
    pub principal_name: Option<String>,
    pub heard: Heard,
}

impl CommandHandler for HearJoinNotice {
    fn execute(self, context: CommandContext) -> Result<(), CommandError> {
        if matches!(self.heard, Heard::Vouched { .. }) && context.slip()?.is_some() {
            return Ok(());
        }
        let id = JoinNoticeId::from(self.node.as_ref());
        let answer = match context.get::<JoinNotice>(&id)? {
            Some(known) if known.heard == self.heard => known.answer,
            Some(_) | None => NoticeAnswer::Open,
        };
        settle(
            &context,
            JoinNotice {
                id,
                reference: self.reference,
                name: self.name,
                hostname: self.hostname,
                principal_name: self.principal_name,
                heard: self.heard,
                answer,
            },
        )
        .map(drop)
    }
}

/// Answers a notice.
///
/// Accepting links the caller and, for a vouch, asks every linked node for this node's slip, which is how the vouch arrives.
/// Accepting an ask only links the asker; vouching for it is
/// [`crate::Vouch`]'s.
#[myko_command]
pub struct AnswerJoinNotice {
    pub node: NodeKey,
    pub answer: JoinAnswer,
}

/// What [`AnswerJoinNotice`] says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(myko_items::schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(crate = "myko_items::schemars"))]
#[serde(rename_all = "snake_case")]
pub enum JoinAnswer {
    Accept,
    Decline,
}

impl CommandHandler for AnswerJoinNotice {
    fn execute(self, context: CommandContext) -> Result<(), CommandError> {
        let Some(notice) = context.get::<JoinNotice>(&JoinNoticeId::from(self.node.as_ref()))?
        else {
            return Err(CommandError::reject("no notice from that node"));
        };
        let answer = match self.answer {
            JoinAnswer::Decline => NoticeAnswer::Declined,
            JoinAnswer::Accept => {
                let descriptor = notice.reference.clone().into_descriptor();
                descriptor.validate().map_err(CommandError::reject)?;
                settle(
                    &context,
                    LinkedPeer {
                        id: LinkedPeerId::from(peer_id(descriptor.endpoint.id).as_ref()),
                        endpoint: descriptor.endpoint,
                        source_node: descriptor.node_id,
                    },
                )?;
                if matches!(notice.heard, Heard::Vouched { .. }) {
                    let own = context
                        .resource::<LocalNodeKey>()
                        .map_err(|_| CommandError::reject("this node has no transport key"))?;
                    let walk = slip_walk(&own.0);
                    let id = serde_json::to_string(&walk)
                        .map_err(|error| CommandError::reject(error.to_string()))?;
                    settle(
                        &context,
                        WatchedWalk {
                            id: WatchedWalkId::from(id),
                            walk,
                        },
                    )?;
                }
                NoticeAnswer::Accepted
            }
        };
        settle(
            &context,
            JoinNotice {
                answer,
                ..notice.as_ref().clone()
            },
        )
        .map(drop)
    }
}

/// What the gate heard and has not handed on yet, and what it last handed on
/// for each caller, so a stream that is answered again and again writes once.
#[derive(Default)]
pub struct Hearing {
    state: Mutex<HearingState>,
    changed: Notify,
}

#[derive(Default)]
struct HearingState {
    /// Each caller's last notice, encoded, which is how it is compared.
    last: BTreeMap<NodeKey, String>,
    unsaved: Vec<HearJoinNotice>,
}

impl Hearing {
    /// Notes what a caller said with a walk it asked for, when the walk is
    /// the one that claim belongs with: a node asking for its own slip asks
    /// to join, and a node asking for this node's slip, showing a slip of its
    /// own for everything, says it vouched.
    ///
    /// A reference that does not name the caller's own key is dropped, so a
    /// caller cannot point this node at another node.
    pub fn heard(
        &self,
        calling: &NodeKey,
        own_slip_asked: OwnSlipAsked,
        slip: Option<&PresentedSlip>,
        introduction: &Introduction,
    ) {
        let heard = match (own_slip_asked, introduction.says, slip) {
            (OwnSlipAsked::Theirs, Says::AsksToJoin, None) => Heard::AsksToJoin,
            (
                OwnSlipAsked::Mine,
                Says::Vouched { at },
                Some(PresentedSlip {
                    principal,
                    role: PermissionRole::Full,
                }),
            ) => Heard::Vouched {
                principal: PrincipalId::from(principal.as_str()),
                at,
            },
            _ => return,
        };
        let Ok(reference) = serde_json::from_str::<NativePeerReference>(&introduction.reference)
        else {
            return;
        };
        if node_key(reference.endpoint().id) != *calling {
            return;
        }
        let notice = HearJoinNotice {
            node: calling.clone(),
            reference,
            name: introduction.name.clone(),
            hostname: introduction.hostname.clone(),
            principal_name: introduction.principal_name.clone(),
            heard,
        };
        let Ok(encoded) = serde_json::to_string(&notice) else {
            return;
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.last.get(calling) == Some(&encoded) {
            return;
        }
        state.last.insert(calling.clone(), encoded);
        state.unsaved.push(notice);
        drop(state);
        self.changed.notify_one();
    }

    /// Waits for, then takes, what was heard since the last call.
    pub async fn next(&self) -> Vec<HearJoinNotice> {
        loop {
            let taken = std::mem::take(
                &mut self
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .unsaved,
            );
            if !taken.is_empty() {
                return taken;
            }
            self.changed.notified().await;
        }
    }

    /// Forgets what was handed on for a caller whose notice could not be
    /// saved, so the next time it is heard it is tried again.
    pub fn unsaved(&self, node: &NodeKey) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last
            .remove(node);
    }
}

/// Whose slip a caller asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnSlipAsked {
    /// The caller's own.
    Theirs,
    /// This node's.
    Mine,
}

/// Saves what the gate hears, for as long as the node runs.
pub fn keep_notices(
    hearing: Arc<Hearing>,
    application: myko::ApplicationHost,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            for notice in hearing.next().await {
                let node = notice.node.clone();
                if let Err(error) = application.exec_command(notice) {
                    tracing::warn!(%error, "a join notice could not be saved");
                    hearing.unsaved(&node);
                }
            }
        }
    })
}
