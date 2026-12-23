use leptos::prelude::*;
use myko_permissions::{
    PERMISSION_STRUCTURE_VERSION, PermissionInspectionStatus, PermissionRole, PermissionRoleId,
    PermissionRule, PermissionStructure,
};

use crate::{PermissionMatrixRow, RoleEdit, RoleRuleChoice, permission_matrix, set_role_rule};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionEditorStatus {
    Loading,
    Ready,
    ReadOnly,
    Stale,
    Denied,
    Unsupported(String),
    Unavailable(String),
    Missing(String),
}
impl PermissionEditorStatus {
    #[must_use]
    pub const fn is_editable(&self) -> bool {
        matches!(self, Self::Ready)
    }
    #[must_use]
    pub const fn is_visible(&self) -> bool {
        matches!(self, Self::Ready | Self::ReadOnly | Self::Stale)
    }
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Loading => "Loading permissions…".into(),
            Self::Ready => "Changes are checked by the server before saving.".into(),
            Self::ReadOnly => "Read-only. Editing requires permission.".into(),
            Self::Stale => "Permissions changed. Reload the draft before editing or saving.".into(),
            Self::Denied => "Permission inspection denied".into(),
            Self::Unsupported(message) | Self::Unavailable(message) | Self::Missing(message) => {
                message.clone()
            }
        }
    }
}

pub fn structure_status(value: &PermissionStructure) -> PermissionEditorStatus {
    if value.version != PERMISSION_STRUCTURE_VERSION {
        return PermissionEditorStatus::Unsupported(format!(
            "Unsupported permission contract version {}",
            value.version
        ));
    }
    match value.status {
        PermissionInspectionStatus::Ready
            if value.revision.is_some() && value.document.is_some() =>
        {
            PermissionEditorStatus::Ready
        }
        PermissionInspectionStatus::Ready => {
            PermissionEditorStatus::Unavailable("Permission snapshot is incomplete.".into())
        }
        PermissionInspectionStatus::Denied => PermissionEditorStatus::Denied,
        PermissionInspectionStatus::Unsupported => PermissionEditorStatus::Unsupported(
            "This server does not support permission inspection".into(),
        ),
        PermissionInspectionStatus::Unavailable => PermissionEditorStatus::Unavailable(format!(
            "Permission information unavailable. {}",
            value.message
        )),
    }
}
fn command_allowed(value: &PermissionStructure, name: &str) -> bool {
    value
        .commands
        .iter()
        .any(|command| command.operation == name && command.allowed)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionEditError {
    NotEditable(PermissionEditorStatus),
    UnknownScope,
    MissingPrincipal,
}
impl std::fmt::Display for PermissionEditError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&match self {
            Self::NotEditable(status) => status.message(),
            Self::UnknownScope => {
                "This scope is not advertised. Obsolete rules can only be removed.".into()
            }
            Self::MissingPrincipal => "This principal no longer exists.".into(),
        })
    }
}
impl std::error::Error for PermissionEditError {}

fn audit_reason(context: String, fallback: &str) -> String {
    if context.trim().is_empty() {
        fallback.into()
    } else {
        context
    }
}

#[derive(Clone, Debug)]
struct RoleDraft {
    revision: u64,
    original: PermissionRole,
    edited: PermissionRole,
}

/// A DOM-free role editor. Consumers own every input, button, and container.
#[derive(Clone, Copy)]
pub struct RoleEditorController {
    structure: Signal<Option<PermissionStructure>>,
    role_id: Signal<PermissionRoleId>,
    draft: RwSignal<Option<RoleDraft>>,
    /// Optional app-supplied audit context. Blank values use an action description.
    pub reason: RwSignal<String>,
    reload_epoch: RwSignal<u64>,
    on_save: Option<Callback<RoleEdit>>,
}
#[must_use]
pub fn use_role_editor(
    structure: Signal<Option<PermissionStructure>>,
    role_id: Signal<PermissionRoleId>,
    on_save: Option<Callback<RoleEdit>>,
) -> RoleEditorController {
    RoleEditorController {
        structure,
        role_id,
        draft: RwSignal::new(None),
        reason: RwSignal::new(String::new()),
        reload_epoch: RwSignal::new(0),
        on_save,
    }
}
impl RoleEditorController {
    fn invalidate(self) {
        if self.draft.get_untracked().is_some() {
            self.draft.set(None);
            self.reason.set(String::new());
        }
    }
    #[must_use]
    pub fn status(self) -> PermissionEditorStatus {
        let _ = self.reload_epoch.get();
        let Some(value) = self.structure.get() else {
            self.invalidate();
            return PermissionEditorStatus::Loading;
        };
        let status = structure_status(&value);
        if status != PermissionEditorStatus::Ready {
            self.invalidate();
            return status;
        }
        let selected = self.role_id.get();
        let current = value
            .document
            .as_ref()
            .and_then(|document| document.roles.iter().find(|role| role.id == selected));
        let Some(current) = current else {
            self.invalidate();
            return PermissionEditorStatus::Missing(
                "This role no longer exists. Reload the current role selection.".into(),
            );
        };
        let Some(revision) = value.revision else {
            return PermissionEditorStatus::Unavailable("Permission revision missing.".into());
        };
        let draft = self.draft.get_untracked();
        if let Some(draft) = draft {
            if draft.original.id != current.id {
                self.invalidate();
                self.draft.set(Some(RoleDraft {
                    revision,
                    original: current.clone(),
                    edited: current.clone(),
                }));
            } else if draft.revision != revision || draft.original != *current {
                return PermissionEditorStatus::Stale;
            }
        } else {
            self.draft.set(Some(RoleDraft {
                revision,
                original: current.clone(),
                edited: current.clone(),
            }));
        }
        if self.on_save.is_none() || !command_allowed(&value, "UpsertPermissionRole") {
            PermissionEditorStatus::ReadOnly
        } else {
            PermissionEditorStatus::Ready
        }
    }
    #[must_use]
    pub fn role(self) -> Option<PermissionRole> {
        self.status()
            .is_visible()
            .then(|| self.draft.get().map(|draft| draft.edited))
            .flatten()
    }
    #[must_use]
    pub fn rows(self) -> Vec<PermissionMatrixRow<String>> {
        if !self.status().is_visible() {
            return vec![];
        }
        self.structure
            .get()
            .map_or_else(Vec::new, |value| permission_matrix(&value.entities))
    }
    #[must_use]
    pub fn rule(self, scope: &str) -> Option<RoleRuleChoice> {
        let role = self.role()?;
        if let Some(rule) = role.rules.iter().find(|rule| rule.scope == scope) {
            return Some(match rule.effect {
                myko_permissions::PermissionEffect::Allow => RoleRuleChoice::Allow,
                #[allow(deprecated, reason = "a stored rule can still hold it")]
                myko_permissions::PermissionEffect::Deny => RoleRuleChoice::Deny,
            });
        }
        self.rows()
            .into_iter()
            .any(|row| {
                [row.read, row.write, row.delete]
                    .into_iter()
                    .flatten()
                    .any(|item| item == scope)
            })
            .then_some(RoleRuleChoice::Inherit)
    }
    #[must_use]
    pub fn obsolete_rules(self) -> Vec<PermissionRule> {
        let advertised: Vec<_> = self
            .rows()
            .into_iter()
            .flat_map(|row| [row.read, row.write, row.delete].into_iter().flatten())
            .collect();
        self.role().map_or_else(Vec::new, |role| {
            role.rules
                .into_iter()
                .filter(|rule| !advertised.contains(&rule.scope))
                .collect()
        })
    }
    /// # Errors
    /// Rejects stale, hidden, read-only, and unadvertised edits.
    pub fn set_rule(self, scope: &str, choice: RoleRuleChoice) -> Result<(), PermissionEditError> {
        self.require_editable()?;
        let advertised = self.rows().into_iter().any(|row| {
            [row.read, row.write, row.delete]
                .into_iter()
                .flatten()
                .any(|item| item == scope)
        });
        if !advertised {
            return Err(PermissionEditError::UnknownScope);
        }
        self.draft.update(|draft| {
            if let Some(draft) = draft {
                set_role_rule(&mut draft.edited, scope, choice);
            }
        });
        Ok(())
    }
    /// # Errors
    /// Only existing obsolete rules can be removed, and the draft must be editable.
    pub fn remove_obsolete(self, scope: &str) -> Result<(), PermissionEditError> {
        self.require_editable()?;
        if !self.obsolete_rules().iter().any(|rule| rule.scope == scope) {
            return Err(PermissionEditError::UnknownScope);
        }
        self.draft.update(|draft| {
            if let Some(draft) = draft {
                set_role_rule(&mut draft.edited, scope, RoleRuleChoice::Inherit);
            }
        });
        Ok(())
    }
    fn require_editable(self) -> Result<(), PermissionEditError> {
        let status = self.status();
        if status.is_editable() {
            Ok(())
        } else {
            Err(PermissionEditError::NotEditable(status))
        }
    }
    /// Discard the draft and load the currently selected role.
    pub fn reload(self) {
        self.draft.set(None);
        self.reason.set(String::new());
        self.reload_epoch
            .update(|epoch| *epoch = epoch.wrapping_add(1));
        let _ = self.status();
    }
    #[must_use]
    pub fn can_submit(self) -> bool {
        self.status().is_editable()
    }
    /// # Errors
    /// Rechecks revision, current role, and capability before invoking the callback.
    pub fn submit(self) -> Result<(), PermissionEditError> {
        self.require_editable()?;
        let reason = audit_reason(self.reason.get_untracked(), "Update role permissions");
        if let (Some(draft), Some(callback)) = (self.draft.get_untracked(), self.on_save) {
            callback.run(RoleEdit {
                expected_revision: draft.revision,
                role: draft.edited,
                reason,
            });
        }
        Ok(())
    }
}
