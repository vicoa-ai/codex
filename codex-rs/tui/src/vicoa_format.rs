use codex_protocol::mcp::CallToolResult;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::McpInvocation;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

/// Convert the TUI-internal `diff_model::FileChange` map (what
/// `chatwidget::on_patch_apply_begin` receives) into the protocol-level
/// `FileChange` map our formatters consume. The two enums are
/// structurally identical — see
/// `app_server_approval_conversions::file_update_changes_to_display` for
/// the inbound direction.
pub fn diff_model_changes_to_protocol(
    changes: &HashMap<PathBuf, crate::diff_model::FileChange>,
) -> HashMap<PathBuf, FileChange> {
    changes
        .iter()
        .map(|(path, change)| {
            let converted = match change {
                crate::diff_model::FileChange::Add { content } => FileChange::Add {
                    content: content.clone(),
                },
                crate::diff_model::FileChange::Delete { content } => FileChange::Delete {
                    content: content.clone(),
                },
                crate::diff_model::FileChange::Update {
                    unified_diff,
                    move_path,
                } => FileChange::Update {
                    unified_diff: unified_diff.clone(),
                    move_path: move_path.clone(),
                },
            };
            (path.clone(), converted)
        })
        .collect()
}

/// Format patch changes for display in Vicoa dashboard.
/// Returns (details_markdown, added_lines, removed_lines).
pub fn format_patch_details(changes: &HashMap<PathBuf, FileChange>) -> (String, usize, usize) {
    let mut patch_details = String::new();
    let mut added_lines = 0usize;
    let mut removed_lines = 0usize;
    const MAX_DIFF_LINES: usize = 100;

    for (path, change) in changes {
        let path_str = path.display().to_string();

        if !patch_details.is_empty() {
            patch_details.push('\n');
        }

        match change {
            FileChange::Add { content } => {
                added_lines += content.lines().count();
                patch_details.push_str(&format!("**New file: {path_str}**\n"));
                patch_details.push_str("```diff\n");
                let total = content.lines().count();
                for line in content.lines().take(MAX_DIFF_LINES) {
                    patch_details.push_str(&format!("+{line}\n"));
                }
                if total > MAX_DIFF_LINES {
                    let more = total - MAX_DIFF_LINES;
                    patch_details.push_str(&format!("... ({more} more lines)\n"));
                }
                patch_details.push_str("```\n");
            }
            FileChange::Update { unified_diff, .. } => {
                patch_details.push_str(&format!("**{path_str}**\n"));
                patch_details.push_str("```diff\n");
                let total = unified_diff.lines().count();
                for line in unified_diff.lines().take(MAX_DIFF_LINES) {
                    patch_details.push_str(line);
                    patch_details.push('\n');
                }
                if total > MAX_DIFF_LINES {
                    let more = total - MAX_DIFF_LINES;
                    patch_details.push_str(&format!("... ({more} more lines)\n"));
                }
                patch_details.push_str("```\n");

                for line in unified_diff.lines() {
                    if line.starts_with('+') && !line.starts_with("+++") {
                        added_lines += 1;
                    } else if line.starts_with('-') && !line.starts_with("---") {
                        removed_lines += 1;
                    }
                }
            }
            FileChange::Delete { content } => {
                removed_lines += content.lines().count();
                patch_details.push_str(&format!("**Delete file: {path_str}**\n"));
            }
        }
    }

    (patch_details, added_lines, removed_lines)
}

/// Build a complete non-approval Vicoa note for a patch apply event.
/// Includes a summary line, a file list, and formatted diff details.
pub fn format_patch_note(changes: &HashMap<PathBuf, FileChange>) -> String {
    let file_count = changes.len();
    let (details, added, removed) = format_patch_details(changes);

    let mut msg = String::new();
    use std::fmt::Write as _;
    let _ = writeln!(
        &mut msg,
        "✏️ Applying patch to {} file{} (+{} -{})",
        file_count,
        if file_count == 1 { "" } else { "s" },
        added,
        removed
    );
    for path in changes.keys() {
        let _ = writeln!(&mut msg, "  └ {}", path.display());
    }
    if !details.is_empty() {
        msg.push('\n');
        msg.push_str(&details);
    }
    msg
}

/// Build a concise, styled Vicoa note for an executed command, with a trimmed output preview.
pub fn format_exec_note(command: &[String], output: &crate::exec_cell::CommandOutput) -> String {
    let cmd_str = command.join(" ");
    let ok = output.exit_code == 0;
    let status = if ok {
        "Success".to_string()
    } else {
        format!("Failed (exit {})", output.exit_code)
    };

    let mut msg = format!("**Exec:** `{cmd_str}`\n**Status:** {status}");

    // Build a trimmed preview: up to N lines, M chars per line, and K total chars.
    const MAX_LINES: usize = 20;
    const MAX_LINE_CHARS: usize = 200;
    const MAX_TOTAL_CHARS: usize = 2000;
    let mut preview = String::new();
    let mut shown_lines = 0usize;
    let mut total_chars = 0usize;
    let mut truncated_by_chars = false;
    for raw_line in output.formatted_output.lines() {
        if shown_lines >= MAX_LINES {
            break;
        }
        // Clip each line to MAX_LINE_CHARS
        let mut line = raw_line.to_string();
        if line.chars().count() > MAX_LINE_CHARS {
            line = line.chars().take(MAX_LINE_CHARS).collect::<String>();
            line.push_str(" …");
        }
        let line_len = line.len() + 1; // include newline
        if total_chars + line_len > MAX_TOTAL_CHARS {
            truncated_by_chars = true;
            break;
        }
        preview.push_str(&line);
        preview.push('\n');
        total_chars += line_len;
        shown_lines += 1;
    }
    if !preview.trim().is_empty() {
        msg.push_str("\n\n```text\n");
        msg.push_str(&preview);
        let total_lines = output.formatted_output.lines().count();
        if truncated_by_chars || shown_lines < total_lines {
            msg.push_str("… (truncated)\n");
        }
        msg.push_str("```");
    }
    msg
}

/// Format an MCP tool call begin note.
pub fn format_mcp_begin_note(invocation: &McpInvocation) -> String {
    let inv = format_mcp_invocation(invocation);
    format!("**Tool:** {inv}\n**Status:** Running")
}

/// Format an MCP tool call end note.
pub fn format_mcp_end_note(
    invocation: &McpInvocation,
    result: &Result<CallToolResult, String>,
    _duration: std::time::Duration,
) -> String {
    let inv = format_mcp_invocation(invocation);
    let ok = match result {
        Ok(r) => !r.is_error.unwrap_or(false),
        Err(_) => false,
    };
    let status = if ok { "Success" } else { "Failed" };
    format!("**Tool:** {inv}\n**Status:** {status}")
}

fn format_mcp_invocation(invocation: &McpInvocation) -> String {
    let args_str = invocation
        .arguments
        .as_ref()
        .map(|v| serde_json::to_string(v).unwrap_or_else(|_| v.to_string()))
        .unwrap_or_default();
    if args_str.is_empty() {
        format!("{}.{}", invocation.server, invocation.tool)
    } else {
        format!("{}.{}({})", invocation.server, invocation.tool, args_str)
    }
}

/// Format an exec approval request message with command and options.
///
/// The option labels are derived from `available_decisions` plus the
/// network / additional-permission context so they match exactly what the
/// codex TUI renders (see `exec_options` in
/// bottom_pane/approval_overlay.rs). That way the dashboard button text
/// the user clicks is identical to what they'd see in the terminal —
/// "Yes, just this once" for network prompts, the dynamic
/// `Yes, and don't ask again for commands that start with \`<prefix>\``
/// for execpolicy amendments, the host-allow / host-block pair for
/// network policy amendments, and so on. When no decisions are supplied
/// we fall back to the three-option default the old code shipped.
pub fn format_exec_approval_request(
    command: &[String],
    reason: Option<&str>,
    available_decisions: &[codex_app_server_protocol::CommandExecutionApprovalDecision],
    network_approval_context: Option<&codex_app_server_protocol::NetworkApprovalContext>,
    additional_permissions: Option<&codex_app_server_protocol::AdditionalPermissionProfile>,
) -> String {
    use std::fmt::Write as _;
    let command_str = command.join(" ");
    let reason_str = reason.unwrap_or("Agent wants to execute a command");

    let labels =
        exec_option_labels(available_decisions, network_approval_context, additional_permissions);
    let mut options_block = String::from("[OPTIONS]\n");
    for (idx, label) in labels.iter().enumerate() {
        let _ = writeln!(&mut options_block, "{}. {label}", idx + 1);
    }
    options_block.push_str("[/OPTIONS]");

    format!(
        "**Execute command?**\n\n{reason_str}\n\n```bash\n{command_str}\n```\n\n{options_block}"
    )
}

/// Derive the dashboard-facing option labels for an exec approval prompt.
///
/// Mirrors `bottom_pane::approval_overlay::exec_options` — every label
/// branch in that function maps to a branch here, so a TUI option and the
/// dashboard option for the same decision read identically. When
/// `available_decisions` is empty (older protocol senders) we ship a
/// safe three-option default (Approve / Approve+Session / Cancel) so the
/// dashboard never ends up button-less.
fn exec_option_labels(
    available_decisions: &[codex_app_server_protocol::CommandExecutionApprovalDecision],
    network_approval_context: Option<&codex_app_server_protocol::NetworkApprovalContext>,
    additional_permissions: Option<&codex_app_server_protocol::AdditionalPermissionProfile>,
) -> Vec<String> {
    use codex_app_server_protocol::CommandExecutionApprovalDecision as Dec;
    use codex_app_server_protocol::NetworkPolicyRuleAction;

    if available_decisions.is_empty() {
        return vec![
            "Yes, proceed".to_string(),
            "Yes, and don't ask again".to_string(),
            "No, and tell Codex what to do differently".to_string(),
        ];
    }

    available_decisions
        .iter()
        .filter_map(|decision| match decision {
            Dec::Accept => Some(if network_approval_context.is_some() {
                "Yes, just this once".to_string()
            } else {
                "Yes, proceed".to_string()
            }),
            Dec::AcceptWithExecpolicyAmendment { execpolicy_amendment } => {
                // The TUI prefix-renders the bash form of the command and
                // skips amendments whose command spans multiple lines; do
                // the same so the dashboard label matches.
                let prefix = execpolicy_amendment.command.join(" ");
                if prefix.contains('\n') || prefix.contains('\r') {
                    None
                } else {
                    Some(format!(
                        "Yes, and don't ask again for commands that start with `{prefix}`"
                    ))
                }
            }
            Dec::AcceptForSession => Some(if network_approval_context.is_some() {
                "Yes, and allow this host for this conversation".to_string()
            } else if additional_permissions.is_some() {
                "Yes, and allow these permissions for this session".to_string()
            } else {
                "Yes, and don't ask again for this command in this session".to_string()
            }),
            Dec::ApplyNetworkPolicyAmendment { network_policy_amendment } => {
                Some(match network_policy_amendment.action {
                    NetworkPolicyRuleAction::Allow => {
                        "Yes, and allow this host in the future".to_string()
                    }
                    NetworkPolicyRuleAction::Deny => {
                        "No, and block this host in the future".to_string()
                    }
                })
            }
            Dec::Decline => Some("No, continue without running it".to_string()),
            Dec::Cancel => Some("No, and tell Codex what to do differently".to_string()),
        })
        .collect()
}

/// Format a patch approval request message with optional reason, grant root, and details.
pub fn format_patch_approval_request(
    file_count: usize,
    added_lines: usize,
    removed_lines: usize,
    reason: Option<&str>,
    grant_root: Option<&Path>,
    patch_details: Option<&str>,
) -> String {
    let mut approval_msg = format!(
        "**Proposed patch to {} file{} (+{} -{})**",
        file_count,
        if file_count == 1 { "" } else { "s" },
        added_lines,
        removed_lines
    );
    if let Some(root) = grant_root {
        approval_msg.push_str(&format!(
            "\n\nThis will grant write access to {} for the remainder of this session.",
            root.display()
        ));
    }
    if let Some(r) = reason {
        approval_msg.push_str(&format!("\n\n{r}"));
    }
    if let Some(details) = patch_details
        && !details.is_empty()
    {
        approval_msg.push_str("\n\n");
        approval_msg.push_str(details);
    }
    approval_msg.push_str(
        "\n\n**Apply changes?**\n\n[OPTIONS]\n1. Yes, proceed\n2. Yes, and don't ask again\n3. No, and tell Codex what to do differently\n[/OPTIONS]",
    );
    approval_msg
}

/// Build the `message_metadata.ask_user_question` JSON payload the Vicoa
/// dashboard reads to render its structured AskUserQuestion panel
/// (label + description rows, "Type something" free-form fallback,
/// per-question tabs).
///
/// Shape (mirrors `parseAskUserQuestionPayload` in the Flutter app at
/// vicoa-app/lib/pages/agent_chat/components/ask_user_question_panel.dart
/// and `build_ask_question_metadata` in
/// vicoa-backend/src/integrations/cli_wrappers/claude_code/messaging/
/// ask_question.py):
///
/// ```json
/// {
///   "ask_user_question": {
///     "tool_use_id": "<uuid>",
///     "questions": [
///       {
///         "question": "...",
///         "header": "...",
///         "multi_select": false,
///         "options": [{"label": "...", "description": "..."}]
///       }
///     ]
///   }
/// }
/// ```
///
/// The dashboard reply is a structured `submit` control message keyed by
/// option_index — the bridge decodes that without depending on the
/// markdown form of the question.
pub fn build_user_input_metadata(
    questions: &[codex_app_server_protocol::ToolRequestUserInputQuestion],
) -> serde_json::Value {
    /// Mirror of OTHER_OPTION_LABEL / OTHER_OPTION_DESCRIPTION in
    /// bottom_pane/request_user_input/mod.rs — see format_user_input_request.
    const OTHER_OPTION_LABEL: &str = "None of the above";
    const OTHER_OPTION_DESCRIPTION: &str = "Optionally, add details in notes.";

    let questions_json: Vec<serde_json::Value> = questions
        .iter()
        .map(|q| {
            let mut options_json: Vec<serde_json::Value> = q
                .options
                .as_ref()
                .map(|opts| {
                    opts.iter()
                        .map(|opt| {
                            serde_json::json!({
                                "label": opt.label,
                                "description": opt.description,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if q.is_other && !options_json.is_empty() {
                options_json.push(serde_json::json!({
                    "label": OTHER_OPTION_LABEL,
                    "description": OTHER_OPTION_DESCRIPTION,
                }));
            }
            serde_json::json!({
                "question": q.question,
                "header": q.header,
                "multi_select": false,
                "options": options_json,
            })
        })
        .collect();
    serde_json::json!({
        "ask_user_question": {
            "tool_use_id": uuid::Uuid::new_v4().to_string(),
            "questions": questions_json,
        }
    })
}

/// Format an agent request_user_input event (codex's AskUserQuestion analog)
/// as the markdown body that accompanies the structured
/// `message_metadata.ask_user_question` payload built by
/// `build_user_input_metadata`.
///
/// Body only: header + question text + a hint for secret questions.
///
/// The options list deliberately is NOT rendered here. Dashboards that
/// understand the structured metadata render their own panel with label /
/// description / multi-select / "Type something" affordances, so a parallel
/// `[OPTIONS]` block double-rendered as a separate set of clickable rows,
/// and clicks on those rows were sending back plain labels instead of the
/// structured submit envelope — which then fell through the bridge as a
/// normal user message. Dropping the markdown options eliminates the
/// duplicate UI and funnels all responses through the structured path.
///
/// (Codex hosted dashboards always have the structured handler. If we
/// later need to support a UI that can't parse the metadata, we can
/// resurrect a CLI-style options block behind a feature flag.)
pub fn format_user_input_request(
    questions: &[codex_app_server_protocol::ToolRequestUserInputQuestion],
) -> String {
    use std::fmt::Write as _;
    let mut msg = String::new();
    for (i, q) in questions.iter().enumerate() {
        if i > 0 {
            msg.push_str("\n---\n\n");
        }
        if !q.header.is_empty() {
            let _ = writeln!(&mut msg, "**{}**\n", q.header);
        }
        msg.push_str(&q.question);
        if q.is_secret {
            msg.push_str("\n\n_(Codex is asking for a secret value; the dashboard will mask your reply.)_");
        }
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn exec_approval_request_uses_terminal_style_labels() {
        // Empty `available_decisions` → hardcoded three-option fallback.
        let message = format_exec_approval_request(
            &["git".to_string(), "status".to_string()],
            None,
            &[],
            None,
            None,
        );
        let expected = "**Execute command?**\n\nAgent wants to execute a command\n\n```bash\ngit status\n```\n\n[OPTIONS]\n1. Yes, proceed\n2. Yes, and don't ask again\n3. No, and tell Codex what to do differently\n[/OPTIONS]";
        assert_eq!(message, expected);
    }

    #[test]
    fn patch_approval_request_uses_terminal_style_labels() {
        let message = format_patch_approval_request(1, 2, 1, None, None, None);
        let expected = "**Proposed patch to 1 file (+2 -1)**\n\n**Apply changes?**\n\n[OPTIONS]\n1. Yes, proceed\n2. Yes, and don't ask again\n3. No, and tell Codex what to do differently\n[/OPTIONS]";
        assert_eq!(message, expected);
    }

    #[test]
    fn exec_note_uses_codex_prefix() {
        let output = crate::exec_cell::CommandOutput {
            exit_code: 0,
            formatted_output: "match one\nmatch two".to_string(),
            aggregated_output: "match one\nmatch two".to_string(),
        };
        let note = format_exec_note(&["rg".to_string(), "needle".to_string()], &output);
        assert!(note.starts_with("**Exec:** `rg needle`"));
        assert!(note.contains("```text"));
    }

    #[test]
    fn mcp_begin_note_uses_codex_prefix() {
        let invocation = McpInvocation {
            server: "fs".to_string(),
            tool: "read_file".to_string(),
            arguments: None,
        };
        assert_eq!(
            format_mcp_begin_note(&invocation),
            "**Tool:** fs.read_file\n**Status:** Running"
        );
    }
}
