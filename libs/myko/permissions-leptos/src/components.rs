use leptos::prelude::*;
use myko_permissions::{
    PERMISSION_STRUCTURE_VERSION, PermissionGroupId, PermissionInspectionStatus,
    PermissionPrincipalInspection, PermissionRole, PermissionRuleSource, PermissionStructure,
};

use crate::controllers::structure_status;
use crate::{
    MembershipEdit, PermissionEditorStatus, RoleEdit, RoleEditorController, RoleRuleChoice,
    inspection_matrix, permission_matrix, permission_tree, use_group_membership_editor,
    use_role_editor,
};

#[component]
pub fn PermissionExplorer(structure: Signal<Option<PermissionStructure>>) -> impl IntoView {
    move || {
        match structure.get() {
        None => view! { <p role="status">"Loading permissions…"</p> }.into_any(),
        Some(value) => match structure_status(&value) {
            PermissionEditorStatus::Ready => view! {
                <section class="myko-permission-explorer">
                    <h2>"Entity permissions"</h2>
                    <p>"Role rules allow read, write, and delete on every row of a type. Securable rows can also be granted one at a time."</p>
                    <table><caption>"Generated scopes and inheritance"</caption>
                        <thead><tr><th>"Entity"</th><th>"Read"</th><th>"Write"</th><th>"Delete"</th></tr></thead>
                        <tbody>{permission_tree(&permission_matrix(&value.entities)).into_iter().map(|item| view! {
                            <tr data-depth=item.depth data-entity=item.row.entity_type.clone() data-display-parent=item.display_parent.clone().unwrap_or_default() data-has-children=item.has_children style=format!("--myko-permission-depth: {}", item.depth)>
                                <th scope="row"><TreeEntityLabel entity=item.row.entity_type.clone() depth=item.depth parents=item.row.parents/></th>
                                <td>{item.row.read.unwrap_or_else(|| "Not advertised".into())}</td>
                                <td>{item.row.write.unwrap_or_else(|| "Not advertised".into())}</td>
                                <td>{item.row.delete.unwrap_or_else(|| "Not advertised".into())}</td></tr>
                        }).collect_view()}</tbody>
                    </table>
                    <details><summary>"Associated operations"</summary>
                        <ul>{value.operations.into_iter().map(|operation| view! {
                            <li><code>{operation.operation}</code>" ("{operation.kind}") "
                                {if operation.mapped { operation.required_scopes.join(" + ") } else { "Unmapped; denied by scoped authorization".into() }}</li>
                        }).collect_view()}</ul>
                    </details>
                    <details><summary>"Stored permission structure"</summary>
                        {value.document.map(|document| view! {
                            <p>{format!("{} principals · {} groups · {} roles · {} memberships · {} bindings · {} overrides", document.principals.len(), document.groups.len(), document.roles.len(), document.memberships.len(), document.bindings.len(), document.overrides.len())}</p>
                            <ul>{document.principals.into_iter().map(|entry| view! { <li>{format!("Principal {}: {} ({:?}, {}) · {} / {}", entry.id, entry.name, entry.kind, if entry.enabled { "enabled" } else { "disabled" }, entry.issuer, entry.subject)}</li> }).collect_view()}</ul>
                            <ul>{document.groups.into_iter().map(|entry| view! { <li>{format!("Group {}: {} ({})", entry.id, entry.name, if entry.enabled { "enabled" } else { "disabled" })}</li> }).collect_view()}</ul>
                            <ul>{document.roles.into_iter().map(|entry| view! { <li>{format!("Role {}: {} ({})", entry.id, entry.name, if entry.enabled { "enabled" } else { "disabled" })}<ul>{entry.rules.into_iter().map(|rule| view! { <li>{format!("{} {:?}", rule.scope, rule.effect)}</li> }).collect_view()}</ul></li> }).collect_view()}</ul>
                            <ul>{document.memberships.into_iter().map(|entry| view! { <li>{format!("Principal {} → group {}", entry.principal_id, entry.group_id)}</li> }).collect_view()}</ul>
                            <ul>{document.bindings.into_iter().map(|binding| view! { <li>{format!("Role {} → {:?}", binding.role_id, binding.grantee)}</li> }).collect_view()}</ul>
                            <ul>{document.overrides.into_iter().map(|entry| view! { <li>{format!("{:?}: {} {:?}", entry.grantee, entry.rule.scope, entry.rule.effect)}</li> }).collect_view()}</ul>
                        })}
                    </details>
                </section>
            }.into_any(),
            state => view! { <p role="alert">{state.message()}</p> }.into_any(),
        },
    }
    }
}

#[component]
fn TreeEntityLabel(entity: String, depth: usize, parents: Vec<String>) -> impl IntoView {
    view! {
        <span class="myko-permission-tree-label"><span aria-hidden="true">{if depth == 0 { "" } else { "↳ " }}</span>{entity}</span>
        {(!parents.is_empty()).then(|| view! { <small>{format!("Inherits from: {}", parents.join(", "))}</small> })}
    }
}

#[component]
pub fn RoleEditor(
    structure: Signal<Option<PermissionStructure>>,
    role: PermissionRole,
    #[prop(optional)] on_save: Option<Callback<RoleEdit>>,
) -> impl IntoView {
    let editor = use_role_editor(structure, Signal::stored(role.id), on_save);
    move || {
        let status = editor.status();
        if !status.is_visible() {
            return view! { <p role="status">{status.message()}</p> }.into_any();
        }
        view! {
            <section class="myko-role-editor">
                <h2>{move || editor.role().map_or_else(String::new, |role| format!("Role: {}", role.name))}</h2>
                <p>"Inherit removes this role's rule. Other roles, overrides, and parent scopes still affect effective access."</p>
                <table><caption>"Role scope rules"</caption><thead><tr><th>"Entity"</th><th>"Read"</th><th>"Write"</th><th>"Delete"</th></tr></thead><tbody>
                    {permission_tree(&editor.rows()).into_iter().map(|item| view! {
                        <tr data-depth=item.depth data-entity=item.row.entity_type.clone() data-display-parent=item.display_parent.clone().unwrap_or_default() data-has-children=item.has_children style=format!("--myko-permission-depth: {}", item.depth)>
                            <th scope="row"><TreeEntityLabel entity=item.row.entity_type.clone() depth=item.depth parents=item.row.parents/></th>
                            <td><RoleRuleCell editor scope=item.row.read/></td>
                            <td><RoleRuleCell editor scope=item.row.write/></td>
                            <td><RoleRuleCell editor scope=item.row.delete/></td>
                        </tr>
                    }).collect_view()}
                </tbody></table>
                <details><summary>"Obsolete rules"</summary><p>"These scopes are no longer advertised. Remove them before saving this role."</p>
                    {move || editor.obsolete_rules().into_iter().map(|rule| {
                        let scope = rule.scope.clone();
                        view! { <p><code>{rule.scope}</code>" "{format!("{:?}", rule.effect)}<button type="button" disabled=move || !editor.status().is_editable() on:click=move |_| { let _ = editor.remove_obsolete(&scope); }>"Remove obsolete rule"</button></p> }
                    }).collect_view()}
                </details>
                <button type="button" disabled=move || !editor.can_submit() on:click=move |_| { let _ = editor.submit(); }>"Save role"</button>
                <button type="button" on:click=move |_| editor.reload()>"Reload role draft"</button>
                <p role="status">{move || editor.status().message()}</p>
            </section>
        }.into_any()
    }
}

#[component]
fn RoleRuleCell(editor: RoleEditorController, scope: Option<String>) -> impl IntoView {
    scope.map_or_else(|| view! { <span>"Not advertised"</span> }.into_any(), |scope| {
        let value_scope = scope.clone();
        let deny_scope = scope.clone();
        view! {
            <select aria-label=format!("Rule for {scope}") disabled=move || !editor.status().is_editable()
                prop:value=move || match editor.rule(&value_scope) { Some(RoleRuleChoice::Allow) => "allow", Some(RoleRuleChoice::Deny) => "deny", _ => "inherit" }
                on:change=move |event| { let _ = editor.set_rule(&scope, RoleRuleChoice::from_value(&event_target_value(&event))); }>
                <option value="inherit">"Inherit"</option><option value="allow">"Allow"</option>
                {(editor.rule(&deny_scope) == Some(RoleRuleChoice::Deny)).then(|| view! { <option value="deny" disabled=true>"Deny (no effect)"</option> })}
            </select>
        }.into_any()
    })
}

#[deprecated(note = "groups grant nothing; assign roles to users or use email role rules")]
#[component]
pub fn GroupMembershipEditor(
    structure: Signal<Option<PermissionStructure>>,
    group_id: PermissionGroupId,
    #[prop(optional)] on_save: Option<Callback<MembershipEdit>>,
) -> impl IntoView {
    let editor = use_group_membership_editor(structure, Signal::stored(group_id), on_save);
    move || {
        let status = editor.status();
        if !status.is_visible() {
            return view! { <p role="status">{status.message()}</p> }.into_any();
        }
        view! {
            <section class="myko-membership-editor"><h2>{editor.group_name().map_or_else(String::new, |name| format!("Group: {name}"))}</h2>
                <ul>{editor.rows().into_iter().map(|row| {
                    let is_member = row.membership.is_some();
                    let principal_id = row.principal.id.clone();
                    view! { <li>{row.principal.name}<button type="button" aria-label=format!("{} {}", if is_member { "Remove" } else { "Add" }, row.principal.subject)
                        disabled=move || !row.editable || !editor.status().is_editable()
                        on:click=move |_| { let _ = editor.set_member(&principal_id, !is_member); }>{if is_member { "Remove member" } else { "Add member" }}</button></li> }
                }).collect_view()}</ul>
                <button type="button" on:click=move |_| editor.reload()>"Reload membership draft"</button>
                <p role="status">{move || editor.status().message()}</p>
            </section>
        }.into_any()
    }
}

#[component]
pub fn PrincipalAccessInspector(
    inspection: Signal<Option<PermissionPrincipalInspection>>,
) -> impl IntoView {
    move || {
        match inspection.get() {
        None => view! { <p role="status">"Select a principal to inspect local grants."</p> }.into_any(),
        Some(value) if value.version != PERMISSION_STRUCTURE_VERSION => view! { <p role="alert">"Unsupported permission inspection version"</p> }.into_any(),
        Some(value) if value.status != PermissionInspectionStatus::Ready => view! { <p role="alert">{value.message}</p> }.into_any(),
        Some(value) => view! {
            <section class="myko-access-inspector"><h2>"Principal local access"</h2>
                <p>"Local grant evaluation only. Token scope ceilings, delegation, external identity availability, and row policies are not evaluated here."</p>
                <p>{value.email.map_or_else(|| "Email unknown: email rules are not evaluated".to_owned(), |email| format!("Email: {email}"))}</p>
                <table><thead><tr><th>"Entity"</th><th>"Read"</th><th>"Write"</th><th>"Delete"</th></tr></thead><tbody>
                    {inspection_matrix(&value.scopes).into_iter().map(|row| view! {
                        <tr><th scope="row">{row.entity_type}</th><td><InspectionCell explanation=row.read/></td><td><InspectionCell explanation=row.write/></td><td><InspectionCell explanation=row.delete/></td></tr>
                    }).collect_view()}
                </tbody></table>
            </section>
        }.into_any(),
    }
    }
}

#[component]
fn InspectionCell(
    explanation: Option<myko_permissions::PermissionScopeExplanation>,
) -> impl IntoView {
    explanation.map_or_else(|| view! { <span>"Not reported"</span> }.into_any(), |scope| view! {
        <span>{if scope.allowed { "Allow" } else { "Deny" }}</span><details><summary>{format!("Why {}?", scope.scope)}</summary><ul>
            {scope.steps.into_iter().map(|step| view! { <li>{format!("{}: {} (distance {})", step.scope, step.decision, step.distance)}
                <ul>{step.sources.into_iter().map(|source| view! { <li>{match source { PermissionRuleSource::PrincipalOverride(id) => format!("Principal override {id}"), PermissionRuleSource::GroupOverride(id) => format!("Group override {id}"), PermissionRuleSource::Role(id) => format!("Role {id}") }}</li> }).collect_view()}</ul>
            </li> }).collect_view()}
        </ul></details>
    }.into_any())
}

#[component]
pub fn PermissionMutationStatus(state: Signal<crate::PermissionMutationState>) -> impl IntoView {
    move || {
        match state.get() {
        crate::PermissionMutationState::Idle => view! { <p role="status">"No pending permission edit."</p> }.into_any(),
        crate::PermissionMutationState::Pending => view! { <p role="status">"Saving permissions… A policy change may disconnect this session."</p> }.into_any(),
        crate::PermissionMutationState::Saved { revision, change_id } => view! { <p role="status">{format!("Saved revision {revision}, change {change_id}. Reconnect to load current permissions.")}</p> }.into_any(),
        crate::PermissionMutationState::Error(error) => view! { <p role="alert">{format!("Permission edit failed: {error}. Reload current permissions before retrying.")}</p> }.into_any(),
        crate::PermissionMutationState::OutcomeUnknown => view! { <p role="alert">"Connection closed before the edit result arrived. The edit may have committed. Reconnect and inspect the current revision before retrying."</p> }.into_any(),
    }
    }
}

/// Row grants on one securable resource. Each scope toggle saves immediately.
#[component]
pub fn ResourceGrantsEditor(
    permissions: crate::PermissionConnection,
    #[prop(into)] resource: Signal<myko_permissions::PermissionResource>,
) -> impl IntoView {
    let grants = crate::use_resource_grants(permissions, resource);
    let scopes = crate::use_grantable_scopes(permissions, resource);
    let subjects = crate::use_grant_subject_options(permissions, resource);
    let (can_edit, apply) = crate::use_grant_changes(permissions, "Edit row access");
    let adding = RwSignal::new(String::new());
    view! {
        <section class="myko-resource-grants">
            <table><caption>"Who can access this row and everything beneath it"</caption>
                <thead><tr><th>"Grantee"</th>{move || scopes.get().into_iter().map(|scope| view! { <th>{scope}</th> }).collect_view()}</tr></thead>
                <tbody>{move || grants.get().into_iter().map(|summary| {
                    let grant = StoredValue::new(summary.grant);
                    view! { <tr><th scope="row">{summary.subject_label}</th>
                        {scopes.get().into_iter().map(|scope| {
                            let checked = grant.with_value(|grant| grant.allow.contains(&scope));
                            view! { <td><input type="checkbox" aria-label=scope.clone() prop:checked=checked disabled=move || !can_edit.get()
                                on:change=move |event| apply.run(vec![crate::set_grant_scope(&grant.get_value(), &scope, event_target_checked(&event))])/></td> }
                        }).collect_view()}</tr> }
                }).collect_view()}</tbody>
            </table>
            {move || grants.get().is_empty().then(|| view! { <p>"No grants on this row."</p> })}
            <label>"Grant access to "
                <select aria-label="Add grantee" disabled=move || !can_edit.get() prop:value=move || adding.get()
                    on:change=move |event| {
                        let key = event_target_value(&event);
                        let first = scopes.get_untracked().into_iter().next();
                        if let (Some(subject), Some(scope)) = (crate::parse_grant_subject(&key), first) {
                            apply.run(vec![crate::new_grant(resource.get_untracked(), subject, vec![scope])]);
                        }
                        adding.set(String::new());
                    }>
                    <option value="">"Choose a role or user…"</option>
                    {move || subjects.get().into_iter().map(|(key, label)| view! { <option value=key>{label}</option> }).collect_view()}
                </select>
            </label>
        </section>
    }
}

/// Email-to-role rules: list, add, and remove. Changes save immediately.
#[component]
pub fn EmailRoleRulesEditor(permissions: crate::PermissionConnection) -> impl IntoView {
    let rules = crate::use_email_role_rules(permissions);
    let role_options = crate::use_email_rule_role_options(permissions);
    let (can_edit, apply) = crate::use_email_rule_changes(permissions, "Edit email role rules");
    let kind = RwSignal::new(crate::EmailMatchKind::Domain);
    let text = RwSignal::new(String::new());
    let role = RwSignal::new(String::new());
    let error = RwSignal::new(None::<String>);
    view! {
        <section class="myko-email-role-rules">
            <ul>{move || rules.get().into_iter().map(|summary| {
                let id = summary.rule.id.clone();
                view! { <li>{format!("{}: {} → {}", crate::EmailMatchKind::of(&summary.rule.email).label(), crate::email_match_text(&summary.rule.email), summary.role_name)}
                    <button type="button" disabled=move || !can_edit.get() on:click=move |_| apply.run(myko_permissions::PermissionRoleRuleChange::Delete(id.clone()))>"Remove"</button></li> }
            }).collect_view()}</ul>
            <select aria-label="Match" on:change=move |event| { if let Some(value) = crate::EmailMatchKind::from_value(&event_target_value(&event)) { kind.set(value); } }>
                {crate::EmailMatchKind::ALL.into_iter().map(|option| view! { <option value=option.value() selected=move || kind.get() == option>{option.label()}</option> }).collect_view()}
            </select>
            <input aria-label="Email match" placeholder=move || kind.get().placeholder() prop:value=move || text.get() on:input=move |event| text.set(event_target_value(&event))/>
            <select aria-label="Role" prop:value=move || role.get() on:change=move |event| role.set(event_target_value(&event))>
                <option value="">"Choose a role…"</option>
                {move || role_options.get().into_iter().map(|(id, name)| view! { <option value=id>{name}</option> }).collect_view()}
            </select>
            <button type="button" disabled=move || !can_edit.get() || role.get().is_empty() on:click=move |_| {
                match crate::email_match(kind.get_untracked(), &text.get_untracked()) {
                    Ok(email) => {
                        apply.run(crate::new_email_role_rule(role.get_untracked().into(), email));
                        text.set(String::new());
                        error.set(None);
                    }
                    Err(message) => error.set(Some(message)),
                }
            }>"Add rule"</button>
            {move || error.get().map(|message| view! { <p role="alert">{message}</p> })}
        </section>
    }
}

/// Users and email rules holding the built-in superadmin role.
#[component]
pub fn SuperadminList(permissions: crate::PermissionConnection) -> impl IntoView {
    let entries = crate::use_superadmins(permissions);
    view! {
        <section class="myko-superadmins">
            <p>"Superadmins bypass every role rule and row grant. The server's configured superadmin email is not listed."</p>
            <ul>{move || entries.get().into_iter().map(|entry| view! {
                <li>{entry.name}" "<small>{match entry.source { crate::SuperadminSource::Binding(_) => "Assigned", crate::SuperadminSource::EmailRule(_) => "Email rule" }}</small></li>
            }).collect_view()}</ul>
            {move || entries.get().is_empty().then(|| view! { <p>"No stored superadmins."</p> })}
        </section>
    }
}
