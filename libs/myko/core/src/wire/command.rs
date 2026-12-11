//! Wire protocol types for commands.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::message::WS_EVENT_COMMAND;
use crate::{
    TS,
    client::MykoProtocol,
    core::command::{CommandId, CommandRequest},
};

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CommandResponse {
    pub response: Value,
    pub tx: String,
}

impl CommandResponse {
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn to_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct WrappedCommand {
    pub command: Value,
    pub command_id: String,
}

/// One partition's execution outcome when a fan-out command partially fails.
/// A failed partition may itself have applied writes; no rollback is implied.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PartitionCommandOutcome {
    pub partition: Option<String>,
    pub ids: Vec<String>,
    pub result: Option<Value>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CommandError {
    pub tx: String,
    pub command_id: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partition_outcomes: Vec<PartitionCommandOutcome>,
    /// Set when the row policy refused one of the command's writes. Kept on
    /// the server: `message` is what the caller may see, and it reports a
    /// row the caller cannot read as not found.
    #[serde(skip)]
    #[ts(skip)]
    pub denied: Option<Box<myko_auth::RowDenied>>,
}

impl CommandError {
    pub fn new(
        tx: impl Into<String>,
        command_id: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            tx: tx.into(),
            command_id: command_id.into(),
            message: message.into(),
            partition_outcomes: Vec::new(),
            denied: None,
        }
    }

    /// A write the row policy refused.
    pub fn forbidden(
        tx: impl Into<String>,
        command_id: impl Into<String>,
        denied: crate::server::WriteDenied,
    ) -> Self {
        Self {
            message: denied.to_string(),
            denied: Some(Box::new(denied.denied)),
            ..Self::new(tx, command_id, "")
        }
    }

    /// Whether the row policy refused this command's write.
    #[must_use]
    pub const fn is_forbidden(&self) -> bool {
        self.denied.is_some()
    }
}

pub enum EncodedCommandMessage {
    Json(String),
    Cbor(Vec<u8>),
}

/// Wrap a `CommandRequest` into a `WrappedCommand` for sending.
///
/// The `CommandRequest` already contains the tx via `#[serde(flatten)]`,
/// so this just serializes and extracts the `command_id`.
///
/// # Errors
///
/// Returns an error when the requested operation cannot be completed.
pub fn wrap_command_request<C: CommandId + Serialize + Clone>(
    request: &CommandRequest<C>,
) -> Result<WrappedCommand, serde_json::Error> {
    let json = serde_json::to_value(request)?;

    Ok(WrappedCommand {
        command: json,
        command_id: request.command_id().to_string(),
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WrappedCommandRef<'a, C> {
    command: &'a CommandRequest<C>,
    command_id: &'a str,
}

#[derive(Serialize)]
struct CommandMessageRef<'a, C> {
    event: &'static str,
    data: WrappedCommandRef<'a, C>,
}

///
/// # Errors
///
/// Returns an error when the requested operation cannot be completed.
pub fn encode_command_message<C: CommandId + Serialize>(
    protocol: MykoProtocol,
    request: &CommandRequest<C>,
) -> Result<EncodedCommandMessage, String> {
    let command_id = request.command_id();
    let message = CommandMessageRef {
        event: WS_EVENT_COMMAND,
        data: WrappedCommandRef {
            command: request,
            command_id: command_id.as_ref(),
        },
    };

    match protocol {
        MykoProtocol::JSON => serde_json::to_string(&message)
            .map(EncodedCommandMessage::Json)
            .map_err(|err| err.to_string()),
        MykoProtocol::CBOR => {
            let mut bytes = Vec::new();
            ciborium::ser::into_writer(&message, &mut bytes).map_err(|e| e.to_string())?;
            Ok(EncodedCommandMessage::Cbor(bytes))
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::CommandError;

    #[test]
    fn ordinary_errors_keep_their_wire_shape_and_accept_old_payloads() {
        let payload = serde_json::json!({"tx": "tx", "commandId": "Command", "message": "denied"});
        let error: CommandError = serde_json::from_value(payload.clone()).expect("legacy payload");
        assert!(error.partition_outcomes.is_empty());
        assert_eq!(
            serde_json::to_value(error).expect("serialize error"),
            payload
        );
        assert_eq!(
            serde_json::to_value(CommandError::new("tx", "Command", "denied"))
                .expect("serialize constructor"),
            payload
        );
    }
}
