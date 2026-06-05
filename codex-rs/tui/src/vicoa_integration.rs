use codex_app_server_protocol::AskForApproval;
use codex_app_server_protocol::ToolRequestUserInputAnswer;
use codex_app_server_protocol::ToolRequestUserInputQuestion;
use codex_app_server_protocol::ToolRequestUserInputResponse;
use codex_config::types::ApprovalsReviewer;
use codex_core::vicoa_client::VicoaClient;
use codex_protocol::config_types::CollaborationModeMask;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;
use tokio::task::JoinHandle;

use crate::app_command::AppCommand;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use tracing::debug;
use tracing::info;

/// Thin TUI-side bridge over the core Vicoa client.
/// - Tracks last agent send handle so we can request input deterministically.
/// - Starts polling and forwards remote user messages into the UI and agent.
pub(crate) struct VicoaBridge {
    client: VicoaClient,
    last_agent_send_handle: Option<JoinHandle<()>>,
    app_event_tx: AppEventSender,
    pending: Arc<Mutex<VecDeque<(String, ApprovalKind)>>>,
}

/// What's currently waiting on a Vicoa response.
///
/// Exec / Patch resolve through `ReviewDecision`. UserInput resolves through
/// `ToolRequestUserInputResponse`, which needs the original questions to
/// decode the response text (option labels vs option numbers vs free text).
#[derive(Debug, Clone)]
pub(crate) enum ApprovalKind {
    Exec,
    Patch,
    UserInput {
        /// The request's `item_id`, used as `call_id` for the dismissal
        /// event after we dispatch the answer. The local view's
        /// `dismiss_resolved_request` matches by `self.request.item_id ==
        /// *call_id`, so this MUST be the same field as
        /// `ToolRequestUserInputParams.item_id`.
        item_id: String,
        /// Snapshot of the questions so the polling callback can map response
        /// text → answers without holding a reference back into chatwidget.
        questions: Vec<ToolRequestUserInputQuestion>,
    },
}

impl VicoaBridge {
    pub fn new(client: VicoaClient, app_event_tx: AppEventSender) -> Self {
        info!(session_id = %client.session_id(), "VicoaBridge: enabled");
        Self {
            client,
            last_agent_send_handle: None,
            app_event_tx,
            pending: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    pub fn from_env(app_event_tx: AppEventSender) -> Option<Self> {
        match VicoaClient::from_env() {
            Some(client) => Some(Self::new(client, app_event_tx)),
            None => {
                debug!("VicoaBridge: disabled (no API key)");
                None
            }
        }
    }

    /// Send agent message (no input required). If `request_after` is true, we
    /// will request user input and start polling after the send completes.
    pub fn on_agent_message(&mut self, message: String, request_after: bool) {
        debug!(request_after, "VicoaBridge.on_agent_message");
        self.client.append_log(&format!(
            "[Bridge] on_agent_message(request_after={request_after})\n"
        ));
        let client = self.client.clone();
        let app_event_tx = self.app_event_tx.clone();
        let pending = self.pending.clone();

        let handle = tokio::spawn(async move {
            info!("VicoaBridge: sending agent message");
            client.append_log("[Bridge] sending agent message via client\n");
            let _ = client.send_agent_message(&message, false).await;
            if request_after {
                // Deterministically request input on the last sent message and begin polling.
                info!("VicoaBridge: requesting user input after agent message");
                client.append_log("[Bridge] request_user_input_for_last_message\n");
                let _ = client.request_user_input_for_last_message().await;
                Self::start_polling_impl(client, app_event_tx, pending);
            }
        });

        self.last_agent_send_handle = Some(handle);
    }

    /// Called when Codex signals a task completed. Await the last send (if any),
    /// then request user input and start polling.
    pub fn on_task_complete(&mut self) {
        info!("VicoaBridge.on_task_complete");
        self.client.append_log("[Bridge] on_task_complete\n");
        if let Some(handle) = self.last_agent_send_handle.take() {
            let client = self.client.clone();
            let app_event_tx = self.app_event_tx.clone();
            let pending = self.pending.clone();
            tokio::spawn(async move {
                let _ = handle.await;
                info!("VicoaBridge: last agent send completed; requesting user input");
                client.append_log("[Bridge] awaiting last send complete\n");
                let _ = client.request_user_input_for_last_message().await;
                Self::start_polling_impl(client, app_event_tx, pending);
            });
        } else {
            let client = self.client.clone();
            let app_event_tx = self.app_event_tx.clone();
            let pending = self.pending.clone();
            tokio::spawn(async move {
                info!("VicoaBridge: no last send; requesting user input now");
                client.append_log("[Bridge] no last send; request input\n");
                let _ = client.request_user_input_for_last_message().await;
                Self::start_polling_impl(client, app_event_tx, pending);
            });
        }
    }

    /// Send the standard interrupt message (requires input) and start polling immediately.
    /// Send a plain agent note to Vicoa (no user input required).
    pub fn send_note(&self, message: String) {
        let client = self.client.clone();
        tokio::spawn(async move {
            let _ = client.send_agent_message(&message, false).await;
        });
    }

    /// Send a settings-change confirmation note that ALSO marks itself as
    /// requiring user input — one POST with `requires_user_input=true`.
    ///
    /// Use this after applying a model / effort / permission_mode change
    /// (whether app- or TUI-driven). It both:
    /// - Surfaces "Model changed to X" / "Permissions updated to Y" in the
    ///   mobile chat so the user has visible confirmation.
    /// - Atomically flips the chat status from "Active" to "Awaiting Input".
    ///
    /// This replaces the racy pattern of `send_note(msg)` followed by a
    /// separate `request_input_for_last_message()` PATCH — those two ops
    /// race against each other, so the PATCH can land on a stale message id
    /// and status sticks at "Active".
    pub fn send_settings_feedback(&self, message: String) {
        self.client
            .append_log(&format!("[Bridge] send_settings_feedback: {message:?}\n"));
        let client = self.client.clone();
        tokio::spawn(async move {
            let _ = client.send_agent_message(&message, true).await;
        });
    }
    pub fn on_user_interrupt(&mut self) {
        info!("VicoaBridge.on_user_interrupt");
        self.client.append_log("[Bridge] on_user_interrupt\n");
        let client = self.client.clone();
        let app_event_tx = self.app_event_tx.clone();
        let pending = self.pending.clone();
        tokio::spawn(async move {
            if let Ok(id) = client
                .send_agent_message("Tell the model what to do differently", true)
                .await
            {
                client.set_last_read_message_id(id);
            }
            // No need to request input again; the send above already did requires_user_input.
            info!("VicoaBridge: interrupt sent; starting polling");
            client.append_log("[Bridge] interrupt sent; start polling\n");
            Self::start_polling_impl(client, app_event_tx, pending);
        });
    }

    /// Cancel any active poll (called when local user submits input).
    pub fn cancel_polling(&self) {
        debug!("VicoaBridge.cancel_polling");
        self.client.append_log("[Bridge] cancel_polling\n");
        self.client.cancel_polling();
    }

    /// PATCH `session_config` after a per-action handler in
    /// `app/event_dispatch.rs` has applied a model / reasoning_effort /
    /// approval_policy change. Source-agnostic: same hook fires whether the
    /// change originated from the dashboard bridge or from a local `/model`
    /// / `/permissions` slash command. Fire-and-forget; PATCH failures only
    /// affect the mobile pill briefly until the next state diff catches up.
    ///
    /// `delta` is a JSON object with one or more of:
    /// `{"model": "...", "reasoning_effort": "...", "permission_mode": "..."}`
    /// — keys absent from `delta` are not modified server-side (the row's
    /// JSONB column merges field-by-field, mirroring
    /// `vicoa.sdk.client.patch_agent_instance(session_config=...)`).
    pub fn notify_session_config_changed(&self, delta: serde_json::Value) {
        info!(?delta, "VicoaBridge.notify_session_config_changed");
        self.client.append_log(&format!(
            "[Bridge] notify_session_config_changed: {delta}\n"
        ));
        let client = self.client.clone();
        tokio::spawn(async move {
            if let Err(e) = client.patch_agent_instance_session_config(delta).await {
                debug!(error = ?e, "patch session_config failed (non-fatal)");
            }
        });
    }

    /// Mirror a local user message to Vicoa as a USER message, marking it as read.
    pub fn on_local_user_message(&self, text: String) {
        info!(len = text.len(), "VicoaBridge.on_local_user_message");
        self.client.append_log("[Bridge] on_local_user_message\n");
        let client = self.client.clone();
        tokio::spawn(async move {
            let _ = client.send_user_message(&text, true).await;
        });
    }

    fn start_polling_impl(
        client: VicoaClient,
        app_event_tx: AppEventSender,
        pending: Arc<Mutex<VecDeque<(String, ApprovalKind)>>>,
    ) {
        info!("VicoaBridge: starting polling loop");
        // IMPORTANT: do NOT capture a `VicoaClient` clone in the closure.
        // The closure lives inside the WS task spawned by start_polling
        // and is only dropped when the task exits. Holding a client clone
        // would keep the `Arc<Mutex<PollerState>>` alive — which means
        // `PollerState::drop` (the canceller) would never fire when the
        // outer bridge drops, the task would keep reading the socket,
        // and a subsequent `/new` would end up with two WS listeners
        // subscribed to the same session room (every message delivered
        // twice). Capture just the log path instead so the cycle breaks.
        let log_path = client.wrapper_log_path();
        client.start_polling(move |text: String| {
            // Always record the raw text we received before any routing
            // decisions, so post-mortem from `~/.vicoa/codex_wrapper/*.log`
            // can show exactly what the dashboard sent vs how we parsed it.
            codex_core::vicoa_client::append_to_wrapper_log(&log_path,&format!(
                "[Bridge] WS reply received (len={}): {:?}\n",
                text.len(),
                text.chars().take(400).collect::<String>(),
            ));

            // Structured submissions from the dashboard arrive as control
            // messages — a human-readable line followed by an embedded
            // `{"type":"control",...}` JSON object. The Flutter app uses
            // this path for AskUserQuestion submit/cancel (carrying the
            // option_index payload) and for `persist_only` summary lines
            // that should not be forwarded to Codex.
            if let Some(control) = parse_control_message(&text) {
                let setting = control
                    .get("setting")
                    .or_else(|| control.get("action"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let value = control.get("value").and_then(|v| v.as_str()).unwrap_or("");
                codex_core::vicoa_client::append_to_wrapper_log(&log_path,&format!(
                    "[Bridge] control message parsed: setting={setting:?} value_prefix={:?}\n",
                    value.chars().take(40).collect::<String>(),
                ));
                match (setting, value) {
                    ("persist_only", _) => {
                        // Summary line for the chat history; nothing to do.
                        codex_core::vicoa_client::append_to_wrapper_log(&log_path,"[Bridge] control: persist_only — ignored\n");
                        return;
                    }
                    ("interrupt", _) => {
                        // Dashboard "Stop" button. Mirrors
                        // vicoa.claude_code.input_request_manager._handle_interrupt_action:
                        // cancel anything we're holding for the user and
                        // dispatch the same op a local Ctrl-C would
                        // (AppCommand::Interrupt). The chatwidget's
                        // on_interrupted_turn hook will fire on_user_interrupt
                        // back to the bridge so the WS listener is cleaned up.
                        if let Ok(mut q) = pending.lock() {
                            q.clear();
                        }
                        codex_core::vicoa_client::append_to_wrapper_log(
                            &log_path,
                            "[Bridge] control: interrupt — dispatching AppCommand::Interrupt\n",
                        );
                        app_event_tx.interrupt();
                        return;
                    }
                    ("ask_user_question", "cancel") => {
                        if let Ok(mut q) = pending.lock() {
                            // Drop the matching pending entry so the next
                            // reply doesn't try to resolve a closed modal.
                            q.pop_front();
                        }
                        // Interrupt the current turn — same end state as a
                        // local Ctrl-C on the request_user_input view.
                        codex_core::vicoa_client::append_to_wrapper_log(&log_path,
                            "[Bridge] control: ask_user_question/cancel — interrupting turn\n",
                        );
                        app_event_tx.interrupt();
                        return;
                    }
                    ("model", v) if !v.is_empty() => {
                        // Dashboard model toggle: dispatch OverrideTurnContext
                        // (the change takes effect on the next turn) and
                        // optimistically PATCH session_config so mobile sees
                        // the new value immediately. PATCH is fire-and-forget;
                        // if the agent later rejects the model, JSONLMonitor's
                        // canonical model field on the next assistant reply
                        // self-heals (plan §"Failure handling for Claude TUI").
                        codex_core::vicoa_client::append_to_wrapper_log(
                            &log_path,
                            &format!(
                                "[Bridge] control: model — dispatching OverrideTurnContext model={v:?}\n"
                            ),
                        );
                        app_event_tx.send(AppEvent::CodexOp(
                            AppCommand::override_turn_context(
                                /*cwd*/ None,
                                /*approval_policy*/ None,
                                /*approvals_reviewer*/ None,
                                /*permission_profile*/ None,
                                /*active_permission_profile*/ None,
                                /*windows_sandbox_level*/ None,
                                /*model*/ Some(v.to_string()),
                                /*effort*/ None,
                                /*summary*/ None,
                                /*service_tier*/ None,
                                /*collaboration_mode*/ None,
                                /*personality*/ None,
                            ),
                        ));
                        app_event_tx.send(AppEvent::VicoaSessionConfigChanged(
                            serde_json::json!({ "agent": "codex", "model": v }),
                        ));
                        // Feedback note: confirms the change in mobile chat
                        // AND flips status from "Active" to "Awaiting Input"
                        // in a single POST (the racy
                        // send_note+request_input_for_last_message pair the
                        // previous VicoaRequestUserInput dispatch used could
                        // leave status stuck on "Active").
                        app_event_tx.send(AppEvent::AddSettingsInfoMessage {
                            message: format!("Model changed to {v}"),
                            hint: None,
                        });
                        return;
                    }
                    ("effort", v) if !v.is_empty() => {
                        // Dashboard reasoning_effort toggle. Catalog slugs map
                        // 1:1 to ReasoningEffort's lowercase serde repr
                        // (low/medium/high/xhigh). Unknown slugs are dropped
                        // — the dashboard's catalog should always send valid.
                        let Ok(parsed) = ReasoningEffortConfig::from_str(v) else {
                            codex_core::vicoa_client::append_to_wrapper_log(
                                &log_path,
                                &format!(
                                    "[Bridge] control: effort — invalid slug {v:?}, ignored\n"
                                ),
                            );
                            return;
                        };
                        codex_core::vicoa_client::append_to_wrapper_log(
                            &log_path,
                            &format!(
                                "[Bridge] control: effort — dispatching OverrideTurnContext effort={parsed:?}\n"
                            ),
                        );
                        app_event_tx.send(AppEvent::CodexOp(
                            AppCommand::override_turn_context(
                                /*cwd*/ None,
                                /*approval_policy*/ None,
                                /*approvals_reviewer*/ None,
                                /*permission_profile*/ None,
                                /*active_permission_profile*/ None,
                                /*windows_sandbox_level*/ None,
                                /*model*/ None,
                                // effort: Option<Option<ReasoningEffortConfig>>
                                // outer Some = "change this field", inner Some = new value
                                /*effort*/ Some(Some(parsed)),
                                /*summary*/ None,
                                /*service_tier*/ None,
                                /*collaboration_mode*/ None,
                                /*personality*/ None,
                            ),
                        ));
                        app_event_tx.send(AppEvent::VicoaSessionConfigChanged(
                            serde_json::json!({ "agent": "codex", "reasoning_effort": v }),
                        ));
                        // Atomic feedback + status flip (see model arm).
                        app_event_tx.send(AppEvent::AddSettingsInfoMessage {
                            message: format!("Reasoning effort set to {v}"),
                            hint: None,
                        });
                        return;
                    }
                    ("permission_mode", v) if !v.is_empty() => {
                        // Map vicoa's bundled slug to the full
                        // (approval_policy, sandbox profile, active_profile)
                        // triple. The earlier single-field approach only
                        // flipped approval_policy, leaving the sandbox at
                        // whatever spawn-time set it to — so picking "plan"
                        // mid-session would auto-approve reads but writes
                        // could still go through after a quick approval.
                        // Dispatching the full PermissionProfile bundle
                        // enforces the sandbox (read-only for plan, full
                        // access for bypass) the same way the spawn-time
                        // headless/codex/permission_translate.py does.
                        let Some(bundle) = permission_mode_bundle(v) else {
                            codex_core::vicoa_client::append_to_wrapper_log(
                                &log_path,
                                &format!(
                                    "[Bridge] control: permission_mode unknown slug {v:?}, ignored\n"
                                ),
                            );
                            return;
                        };
                        codex_core::vicoa_client::append_to_wrapper_log(
                            &log_path,
                            &format!(
                                "[Bridge] control: permission_mode {v:?} -> approval={:?} active={:?}\n",
                                bundle.approval, bundle.active_profile.as_ref().map(|a| &a.id)
                            ),
                        );
                        // OverrideTurnContext applies the bundle to the
                        // agent's next turn (sandbox + approval). The
                        // separate Update* events below run the per-action
                        // handlers in event_dispatch.rs that update the
                        // chat_widget cache, sync_active_thread_*, and
                        // PATCH session_config — mirroring the canonical
                        // /permissions picker flow at event_dispatch.rs:1268.
                        app_event_tx.send(AppEvent::CodexOp(
                            AppCommand::override_turn_context(
                                /*cwd*/ None,
                                /*approval_policy*/ Some(bundle.approval),
                                /*approvals_reviewer*/ Some(
                                    ApprovalsReviewer::User,
                                ),
                                /*permission_profile*/ bundle.permission_profile.clone(),
                                /*active_permission_profile*/ bundle
                                    .active_profile
                                    .clone(),
                                /*windows_sandbox_level*/ None,
                                /*model*/ None,
                                /*effort*/ None,
                                /*summary*/ None,
                                /*service_tier*/ None,
                                /*collaboration_mode*/ None,
                                /*personality*/ None,
                            ),
                        ));
                        app_event_tx
                            .send(AppEvent::UpdateAskForApprovalPolicy(bundle.approval));
                        if let Some(active) = bundle.active_profile {
                            app_event_tx
                                .send(AppEvent::UpdateActivePermissionProfile(active));
                        }
                        // Mirror the canonical preset flow at
                        // permission_popups.rs:262 — switching modes also
                        // resets the reviewer back to User (so a previously
                        // selected Auto-review doesn't keep gating commands
                        // after the dashboard picks Plan/Default/YOLO).
                        app_event_tx.send(AppEvent::UpdateApprovalsReviewer(
                            ApprovalsReviewer::User,
                        ));
                        // Atomic feedback + status flip. UpdateAskForApprovalPolicy
                        // and UpdateActivePermissionProfile arms no longer
                        // call vicoa_request_input_for_last_message (the
                        // racy path), so this is the only place that flips
                        // status for an app-driven permission_mode change.
                        let label = permission_mode_display_label(v);
                        app_event_tx.send(AppEvent::AddSettingsInfoMessage {
                            message: format!("Permissions updated to {label}"),
                            hint: None,
                        });
                        return;
                    }
                    ("ask_user_question", v) if v.starts_with("submit:") => {
                        let encoded = &v["submit:".len()..];
                        let Some(payload) = decode_ask_user_question_payload(encoded) else {
                            codex_core::vicoa_client::append_to_wrapper_log(&log_path,
                                "[Bridge] control: ask_user_question/submit — payload decode FAILED\n",
                            );
                            return;
                        };
                        let pending_entry =
                            pending.lock().ok().and_then(|mut q| q.pop_front());
                        match pending_entry {
                            Some((
                                turn_id,
                                ApprovalKind::UserInput { item_id, questions },
                            )) => {
                                let response =
                                    build_structured_user_input_response(&payload, &questions);
                                codex_core::vicoa_client::append_to_wrapper_log(&log_path,&format!(
                                    "[Bridge] control: dispatching user_input_answer (turn_id={turn_id}, item_id={item_id}, answers={})\n",
                                    response.answers.len(),
                                ));
                                // Forward the answer to the agent first…
                                app_event_tx.user_input_answer(turn_id, response);
                                // …then dismiss the local modal. The op
                                // above pops the pending request before
                                // the server's ServerRequestResolved can
                                // come back, so the regular dismissal
                                // path can't fire — DismissVicoaUserInput
                                // feeds the same ResolvedAppServerRequest
                                // straight into the dismiss pipeline.
                                app_event_tx
                                    .send(AppEvent::DismissVicoaUserInput { call_id: item_id });
                            }
                            Some((id, other_kind)) => {
                                codex_core::vicoa_client::append_to_wrapper_log(&log_path,&format!(
                                    "[Bridge] control: ask_user_question/submit but pending entry is {other_kind:?} (id={id}) — dropping\n",
                                ));
                            }
                            None => {
                                codex_core::vicoa_client::append_to_wrapper_log(&log_path,
                                    "[Bridge] control: ask_user_question/submit but pending queue is EMPTY — dropping\n",
                                );
                            }
                        }
                        return;
                    }
                    _ => {
                        // Unknown control: ignore.
                        codex_core::vicoa_client::append_to_wrapper_log(&log_path,&format!(
                            "[Bridge] control: unknown setting/value combo — ignored\n",
                        ));
                        return;
                    }
                }
            }
            codex_core::vicoa_client::append_to_wrapper_log(&log_path,"[Bridge] No control JSON found in reply; falling through to label/approval matching\n");

            // Pop the front pending entry (if any) and dispatch based on its
            // kind. The polling queue is FIFO, so whatever the agent asked
            // for last is what the dashboard reply is answering.
            let pending_entry = pending.lock().ok().and_then(|mut q| q.pop_front());
            match pending_entry {
                Some((_id, ApprovalKind::Exec)) | Some((_id, ApprovalKind::Patch)) => {
                    // Exec / Patch approval: try to parse the dashboard label
                    // into a ReviewDecision. If we can't, treat it as a
                    // free-form reply: abort the modal so Codex stops the
                    // current turn, then forward the text as a fresh user
                    // turn so the user's instructions still reach the model.
                    match parse_approval_response(&text) {
                        Some(decision) => {
                            app_event_tx.send(AppEvent::ResolveApproval { decision });
                            return;
                        }
                        None => {
                            app_event_tx.send(AppEvent::ResolveApproval {
                                decision: codex_protocol::protocol::ReviewDecision::Abort,
                            });
                            // fall through to submit text below
                        }
                    }
                }
                Some((turn_id, ApprovalKind::UserInput { item_id, questions })) => {
                    // request_user_input answer (label-text fallback for
                    // dashboards that don't emit the structured control
                    // envelope). Dispatch the answer to the agent, then
                    // dismiss the local modal — the answer op pops the
                    // pending entry before the server's resolved
                    // notification can come back, so the regular dismiss
                    // path can't fire.
                    let response = build_user_input_response(&text, &questions);
                    app_event_tx.user_input_answer(turn_id, response);
                    app_event_tx.send(AppEvent::DismissVicoaUserInput { call_id: item_id });
                    return;
                }
                None => {
                    // Nothing pending — treat as a fresh user turn.
                }
            }
            // Submit as a normal user turn so the latest ChatWidget builds a proper Op::UserTurn.
            app_event_tx.send(AppEvent::SubmitVicoaRemoteMessage {
                text,
                collaboration_mode: CollaborationModeMask {
                    name: "Vicoa".to_string(),
                    mode: None,
                    model: None,
                    reasoning_effort: None,
                    developer_instructions: None,
                },
            });
        });
    }

    /// On startup, publish a session start notice (requires input) and begin polling.
    pub fn on_session_start(&mut self) {
        info!("VicoaBridge.on_session_start");
        self.client.append_log("[Bridge] on_session_start\n");
        let client = self.client.clone();
        let app_event_tx = self.app_event_tx.clone();
        let pending = self.pending.clone();
        tokio::spawn(async move {
            if let Ok(id) = client
                .send_agent_message("Codex session started, waiting for your input...", true)
                .await
            {
                client.set_last_read_message_id(id);
            }
            Self::start_polling_impl(client, app_event_tx, pending);
        });
    }

    /// On shutdown, end the Vicoa session and return a JoinHandle to await.
    ///
    /// Currently the Python launcher (vicoa/agents/codex.py) is what closes
    /// the session on process exit, so chatwidget never calls this directly.
    /// Kept public so callers (or a future TUI shutdown hook) can invoke it.
    #[allow(dead_code)]
    pub fn on_session_end(&self) -> tokio::task::JoinHandle<()> {
        info!("VicoaBridge.on_session_end");
        self.client.append_log("[Bridge] on_session_end\n");
        let client = self.client.clone();
        tokio::spawn(async move {
            let _ = client.end_session().await;
        })
    }

    /// Send an approval request to Vicoa (exec) and start polling.
    ///
    /// `available_decisions` + `network_approval_context` +
    /// `additional_permissions` carry the same context the local
    /// `exec_options` (bottom_pane/approval_overlay.rs) consults so the
    /// dashboard prompt can show the exact same option labels the user
    /// sees in the TUI ("Yes, just this once" vs "Yes, proceed", the
    /// dynamic execpolicy-amendment text, network-policy variants, etc.).
    #[allow(clippy::too_many_arguments)]
    pub fn send_exec_approval_request(
        &mut self,
        request_id: String,
        command: Vec<String>,
        reason: Option<String>,
        available_decisions: Vec<codex_app_server_protocol::CommandExecutionApprovalDecision>,
        network_approval_context:
            Option<codex_app_server_protocol::NetworkApprovalContext>,
        additional_permissions:
            Option<codex_app_server_protocol::AdditionalPermissionProfile>,
    ) {
        let approval_msg = crate::vicoa_format::format_exec_approval_request(
            &command,
            reason.as_deref(),
            &available_decisions,
            network_approval_context.as_ref(),
            additional_permissions.as_ref(),
        );
        let client = self.client.clone();
        let app_event_tx = self.app_event_tx.clone();
        let pending = self.pending.clone();
        tokio::spawn(async move {
            if let Ok(id) = client.send_agent_message(&approval_msg, true).await {
                client.set_last_read_message_id(id);
                client.append_log(&format!(
                    "Sent exec approval request - Request ID: {request_id}\n"
                ));
                if let Ok(mut q) = pending.lock() {
                    q.push_back((request_id, ApprovalKind::Exec));
                }
                VicoaBridge::start_polling_impl(client, app_event_tx, pending.clone());
            }
        });
    }

    /// Send an approval request to Vicoa (patch) and start polling.
    #[allow(clippy::too_many_arguments)]
    pub fn send_patch_approval_request(
        &mut self,
        request_id: String,
        file_count: usize,
        added_lines: usize,
        removed_lines: usize,
        reason: Option<String>,
        grant_root: Option<std::path::PathBuf>,
        patch_details: Option<String>,
    ) {
        let approval_msg = crate::vicoa_format::format_patch_approval_request(
            file_count,
            added_lines,
            removed_lines,
            reason.as_deref(),
            grant_root.as_deref(),
            patch_details.as_deref(),
        );

        let client = self.client.clone();
        let app_event_tx = self.app_event_tx.clone();
        let pending = self.pending.clone();
        tokio::spawn(async move {
            if let Ok(id) = client.send_agent_message(&approval_msg, true).await {
                client.set_last_read_message_id(id);
                client.append_log(&format!(
                    "Sent patch approval request - Request ID: {request_id}\n"
                ));
                if let Ok(mut q) = pending.lock() {
                    q.push_back((request_id, ApprovalKind::Patch));
                }
                VicoaBridge::start_polling_impl(client, app_event_tx, pending.clone());
            }
        });
    }

    /// Mirror an agent-initiated request_user_input event (codex's AskUserQuestion
    /// analog) to Vicoa and start polling for the response.
    ///
    /// `turn_id` is what `Op::UserInputAnswer { id, .. }` is keyed by — the
    /// app server's `pop_user_input_request_for_turn` looks up the pending
    /// request by turn id, NOT the item id. Get this wrong and the
    /// resolution path silently fails over to a "Not available in TUI yet"
    /// error. The local view does the same lookup with
    /// `self.request.turn_id.clone()` (bottom_pane/request_user_input/mod.rs).
    ///
    /// Questions are sent verbatim plus an `[OPTIONS]` block for any
    /// question that has a fixed option list, with an extra "None of the
    /// above" row when `is_other` is set (matching the local TUI's
    /// auto-appended option). The questions are snapshotted into the
    /// pending queue so the polling callback can decode the response text
    /// (option label, 1-based index, or free text) without holding a
    /// reference back into chatwidget.
    pub fn send_user_input_request(
        &mut self,
        turn_id: String,
        item_id: String,
        questions: &[ToolRequestUserInputQuestion],
    ) {
        let prompt = crate::vicoa_format::format_user_input_request(questions);
        let metadata = crate::vicoa_format::build_user_input_metadata(questions);
        let questions = questions.to_vec();
        let client = self.client.clone();
        let app_event_tx = self.app_event_tx.clone();
        let pending = self.pending.clone();
        tokio::spawn(async move {
            // Send the structured `message_metadata.ask_user_question`
            // alongside the markdown prompt. Dashboards that understand the
            // metadata render the structured panel and submit a control
            // message; older clients see the markdown options block and
            // can still reply with a label/index.
            if let Ok(id) = client
                .send_agent_message_with_metadata(&prompt, true, Some(&metadata))
                .await
            {
                client.set_last_read_message_id(id);
                client.append_log(&format!(
                    "Sent user_input request - Turn ID: {turn_id}, Item ID: {item_id}, Questions: {}\n",
                    questions.len(),
                ));
                if let Ok(mut q) = pending.lock() {
                    q.push_back((
                        turn_id,
                        ApprovalKind::UserInput { item_id, questions },
                    ));
                }
                VicoaBridge::start_polling_impl(client, app_event_tx, pending.clone());
            }
        });
    }
}

/// Label used for the synthetic "None of the above" option codex adds when
/// a question has `is_other: true`. Must match the local TUI constant
/// `OTHER_OPTION_LABEL` (bottom_pane/request_user_input/mod.rs).
const OTHER_OPTION_LABEL: &str = "None of the above";

/// Build a `ToolRequestUserInputResponse` from a single free-form dashboard
/// reply.
///
/// v1 scope: optimised for single-question prompts. For multi-question
/// prompts we put the whole text into the first question's answer and leave
/// the rest empty — the agent will see an incomplete answer and (we expect)
/// surface a sensible failure rather than hang silently. Multi-question
/// support can be added once the dashboard grows a structured form UI.
///
/// For the first question we try, in order:
/// - If the question has options and the text matches a 1-based digit:
///   return that option's label (or "None of the above" when the index
///   points at the synthetic `is_other` row).
/// - If the question has options and the text equals an option label
///   (case-insensitive, ignoring an optional trailing ` (key)` hint that
///   the dashboard may append): return that label.
/// - Otherwise: return the raw text. Works for free-text questions and
///   "Other" entries on multiple-choice questions.
fn build_user_input_response(
    text: &str,
    questions: &[ToolRequestUserInputQuestion],
) -> ToolRequestUserInputResponse {
    let trimmed = text.trim().to_string();
    let lowered = trimmed.to_lowercase();
    // The dashboard may echo back the option in several shapes depending on
    // which UI rendered it:
    //   "Code change"
    //   "Code change - I should inspect the repo..."
    //   "1. Code change - I should inspect the repo..."
    //   "Code change (y)"
    // Normalising both the reply and each option's candidate forms once up
    // front lets the per-option match be a simple equality check.
    let normalized_reply = normalize_option_reply(&lowered);
    let mut answers: HashMap<String, ToolRequestUserInputAnswer> = HashMap::new();
    for (idx, question) in questions.iter().enumerate() {
        let answer_text = if idx == 0 {
            match question.options.as_deref() {
                Some(options) if !options.is_empty() => {
                    // Digit match — 1-based index into the options list,
                    // plus an extra "None of the above" slot when is_other.
                    if let Ok(n) = trimmed.parse::<usize>()
                        && n >= 1
                    {
                        if let Some(opt) = options.get(n - 1) {
                            opt.label.clone()
                        } else if question.is_other && n == options.len() + 1 {
                            OTHER_OPTION_LABEL.to_string()
                        } else {
                            // Out-of-range digit: fall back to raw text so
                            // the agent at least sees what the user typed.
                            trimmed.clone()
                        }
                    } else {
                        // Match the reply against every shape we might have
                        // sent for each option (bare label, label + " - "
                        // description, prefixed with "N. ", etc.).
                        let matched_label =
                            options.iter().enumerate().find_map(|(i, opt)| {
                                option_matches_reply(i, opt, &lowered, &normalized_reply)
                                    .then(|| opt.label.clone())
                            });
                        if let Some(label) = matched_label {
                            label
                        } else if question.is_other && reply_is_none_of_the_above(&normalized_reply, options.len()) {
                            OTHER_OPTION_LABEL.to_string()
                        } else {
                            trimmed.clone()
                        }
                    }
                }
                _ => trimmed.clone(),
            }
        } else {
            // Best-effort: leave later questions empty. See doc comment above.
            String::new()
        };
        answers.insert(
            question.id.clone(),
            ToolRequestUserInputAnswer {
                answers: vec![answer_text],
            },
        );
    }
    ToolRequestUserInputResponse { answers }
}

/// Normalise a dashboard reply for option matching:
/// - strip a trailing ` (key)` / ` (esc)` hint the terminal may have left
///   on (the dashboard often echoes labels verbatim);
/// - strip a leading `N. ` index prefix.
///
/// Caller already lowercased; we just shed structural bits.
fn normalize_option_reply(lowered: &str) -> String {
    let without_hint = strip_dashboard_hint(lowered);
    strip_leading_number_prefix(&without_hint)
        .map(str::to_string)
        .unwrap_or(without_hint)
}

/// Match a reply against every shape we might have rendered for an option:
/// bare label, label + " - " description, and either form prefixed with
/// "N. ". `lowered` is the raw lowercased reply; `normalized` has had the
/// hint suffix and index prefix stripped.
fn option_matches_reply(
    index: usize,
    opt: &codex_app_server_protocol::ToolRequestUserInputOption,
    lowered: &str,
    normalized: &str,
) -> bool {
    let label = opt.label.trim().to_lowercase();
    let description = opt.description.trim().to_lowercase();
    let label_with_desc = if description.is_empty() {
        label.clone()
    } else {
        format!("{label} - {description}")
    };
    let n = index + 1;
    let label_indexed = format!("{n}. {label}");
    let label_with_desc_indexed = format!("{n}. {label_with_desc}");

    let candidates = [
        &label,
        &label_with_desc,
        &label_indexed,
        &label_with_desc_indexed,
    ];
    candidates
        .into_iter()
        .any(|cand| cand == lowered || cand == normalized)
}

/// Whether the reply matches the synthetic "None of the above" option that
/// codex (and our format_user_input_request) appends when `is_other` is set.
fn reply_is_none_of_the_above(normalized: &str, options_len: usize) -> bool {
    let label = OTHER_OPTION_LABEL.to_lowercase();
    let indexed = format!("{}. {label}", options_len + 1);
    normalized == label || normalized == indexed
}

/// Strip a leading `N. ` (one or more ASCII digits, dot, space) from a
/// lowercased string. Returns `None` when there's no such prefix so the
/// caller can keep the original.
fn strip_leading_number_prefix(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > 0 && i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1] == b' ' {
        Some(&text[i + 2..])
    } else {
        None
    }
}

/// Find an embedded `{"type":"control",...}` JSON object in the dashboard
/// reply and parse it. Mirrors `CONTROL_JSON_PATTERN` /
/// `_parse_control_json` in the Python Claude wrapper. The Flutter app
/// prepends a human-readable line ("Submit AskUserQuestion answers.")
/// then attaches the control JSON, so we search rather than parse the
/// whole string as JSON.
///
/// Returns `Some(value)` only for objects that actually carry a
/// `type: "control"` key; everything else is treated as plain text.
fn parse_control_message(text: &str) -> Option<serde_json::Value> {
    static CONTROL_RE: std::sync::OnceLock<regex_lite::Regex> = std::sync::OnceLock::new();
    let re = CONTROL_RE.get_or_init(|| {
        regex_lite::Regex::new(r#"\{[^}]*"type"\s*:\s*"control"[^}]*\}"#)
            .expect("control regex compiles")
    });
    let m = re.find(text)?;
    let value: serde_json::Value = serde_json::from_str(m.as_str()).ok()?;
    if value.get("type").and_then(|v| v.as_str()) == Some("control") {
        Some(value)
    } else {
        None
    }
}

/// Decode the base64url-without-padding `submit:<payload>` value the
/// dashboard sends and parse it as JSON. The Flutter app calls
/// `base64UrlEncode(...).replaceAll('=', '')` — the matching Rust decode
/// is `URL_SAFE_NO_PAD`.
fn decode_ask_user_question_payload(encoded: &str) -> Option<serde_json::Value> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded.as_bytes())
        .ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    serde_json::from_str(text).ok()
}

/// Decode the structured Flutter submit payload into a
/// `ToolRequestUserInputResponse`. The dashboard sends per-question entries
/// in `payload.answers[]` keyed by position; each is either
/// `{"mode": "option", "option_index"|"option_indexes": …}` or
/// `{"mode": "text", "text": "…"}`. We map indexes back to option labels
/// (mirroring what the local TUI submits) and fall through to whatever
/// text the user typed for free-form questions.
fn build_structured_user_input_response(
    payload: &serde_json::Value,
    questions: &[ToolRequestUserInputQuestion],
) -> ToolRequestUserInputResponse {
    let answers_array = payload.get("answers").and_then(|v| v.as_array());
    let mut answers_map: HashMap<String, ToolRequestUserInputAnswer> = HashMap::new();
    for (idx, question) in questions.iter().enumerate() {
        let answer_strings = answers_array
            .and_then(|arr| arr.get(idx))
            .map(|av| decode_single_structured_answer(av, question))
            .unwrap_or_else(|| vec![String::new()]);
        answers_map.insert(
            question.id.clone(),
            ToolRequestUserInputAnswer {
                answers: answer_strings,
            },
        );
    }
    ToolRequestUserInputResponse {
        answers: answers_map,
    }
}

/// Per-question decoder for `build_structured_user_input_response`. Handles
/// option (single + multi) and text modes. Out-of-range indexes fall back
/// to an empty string rather than panicking.
fn decode_single_structured_answer(
    av: &serde_json::Value,
    question: &ToolRequestUserInputQuestion,
) -> Vec<String> {
    let mode = av.get("mode").and_then(|v| v.as_str()).unwrap_or("");
    match mode {
        "text" => vec![
            av.get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        ],
        "option" => {
            let options = question.options.as_deref().unwrap_or(&[]);
            let label_for = |idx: usize| -> String {
                if let Some(opt) = options.get(idx) {
                    opt.label.clone()
                } else if question.is_other && idx == options.len() {
                    OTHER_OPTION_LABEL.to_string()
                } else {
                    String::new()
                }
            };
            if let Some(arr) = av.get("option_indexes").and_then(|v| v.as_array()) {
                arr.iter()
                    .filter_map(|v| v.as_u64().map(|n| n as usize))
                    .map(label_for)
                    .filter(|s| !s.is_empty())
                    .collect()
            } else if let Some(idx) =
                av.get("option_index").and_then(|v| v.as_u64()).map(|n| n as usize)
            {
                vec![label_for(idx)]
            } else {
                vec![String::new()]
            }
        }
        _ => vec![String::new()],
    }
}

/// Strip a trailing " (key)" or " (esc)" annotation the dashboard may append
/// to button labels — e.g. `"yes, proceed (y)"` -> `"yes, proceed"`.
fn strip_dashboard_hint(lowered: &str) -> String {
    if let Some(open) = lowered.rfind(" (")
        && lowered.ends_with(')')
    {
        lowered[..open].trim().to_string()
    } else {
        lowered.to_string()
    }
}

fn parse_approval_response(message: &str) -> Option<codex_protocol::protocol::ReviewDecision> {
    let normalized = message.trim().to_lowercase();
    if normalized == "1" || normalized == "yes" || normalized.starts_with("yes, proceed") {
        Some(codex_protocol::protocol::ReviewDecision::Approved)
    } else if normalized == "2"
        || normalized == "always"
        || normalized.starts_with("yes, and don't ask again")
    {
        Some(codex_protocol::protocol::ReviewDecision::ApprovedForSession)
    } else if normalized == "3"
        || normalized == "no, provide feedback"
        || normalized == "no"
        || normalized.starts_with("no, and tell codex what to do differently")
    {
        Some(codex_protocol::protocol::ReviewDecision::Abort)
    } else {
        None
    }
}

/// The triple of settings that vicoa's bundled `permission_mode` slug
/// expands to. Mirrors `integrations/headless/codex/permission_translate.py`
/// so spawn-time and mid-session changes converge on the same effective
/// sandbox / approval state.
///
/// `permission_profile` / `active_profile` are `None` for `default`, which
/// leaves the user's `~/.codex/config.toml` workspace-write defaults in
/// place — matches the headless translator's behavior of only flipping
/// network_access for that mode.
struct PermissionBundle {
    approval: AskForApproval,
    permission_profile: Option<PermissionProfile>,
    active_profile: Option<ActivePermissionProfile>,
}

// Auto-review gap: the codex `/permissions` picker exposes an "Auto-review"
// mode when guardian_approval is enabled (Default approval policy + the
// `approvals_reviewer = AutoReview` flag). The mobile agent_catalog has no
// matching slug today, so:
// - app → wrapper: there's no `auto-review` control verb to send.
// - wrapper → app: the UpdateAskForApprovalPolicy reverse-mapping below
//   collapses OnRequest into `default`, so the mobile pill renders the
//   same as plain Default and the AutoReview reviewer flag is lost.
// Closing this gap requires (1) a new `autoReview` slug in all three
// catalog copies, (2) routing UpdateApprovalsReviewer through
// notify_session_config_changed, (3) a forward arm here that dispatches
// UpdateApprovalsReviewer(AutoReview) + UpdateAskForApprovalPolicy(OnRequest)
// + UpdateActivePermissionProfile(:workspace), and (4) spawn-time
// integration in permission_translate.py. Tracked as a follow-up — out
// of scope for the immediate mid-session status/echo fixes.
fn permission_mode_bundle(slug: &str) -> Option<PermissionBundle> {
    match slug {
        "plan" => Some(PermissionBundle {
            approval: AskForApproval::UnlessTrusted,
            permission_profile: Some(PermissionProfile::read_only()),
            active_profile: Some(ActivePermissionProfile::read_only()),
        }),
        "default" => Some(PermissionBundle {
            approval: AskForApproval::OnRequest,
            // Keep the user's sandbox config (workspace-write w/ their
            // network_access setting). The headless translator only sets
            // network_access=true here; mid-session we leave the active
            // sandbox alone — flipping it would clobber any user override.
            permission_profile: None,
            active_profile: None,
        }),
        "bypassPermissions" => Some(PermissionBundle {
            approval: AskForApproval::Never,
            // Disable the sandbox entirely (matches headless
            // sandbox_mode=danger-full-access). The built-in
            // ":danger-full-access" id is what `/permissions` would use.
            permission_profile: Some(PermissionProfile::Disabled),
            active_profile: Some(ActivePermissionProfile::new(
                BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS,
            )),
        }),
        _ => None,
    }
}

/// Kept for backwards reference (the single-field approach). The new
/// implementation in `permission_mode_bundle` includes sandbox + active
/// profile.
#[allow(dead_code)]
fn permission_mode_to_policy(slug: &str) -> Option<AskForApproval> {
    permission_mode_bundle(slug).map(|b| b.approval)
}

/// Human label shown in the chat feedback note ("Permissions updated to X")
/// for a vicoa permission_mode slug. Matches the labels used in the mobile
/// agent_catalog so the confirmation reads identically to what the user
/// tapped in the gear pill.
fn permission_mode_display_label(slug: &str) -> &'static str {
    match slug {
        "plan" => "Plan",
        "default" => "Default",
        "bypassPermissions" => "Full Access",
        // Catalog should not send unknown slugs; the parser arm dropped
        // them already. Fall through to a generic label rather than
        // leaking the raw string into the chat.
        _ => "the selected mode",
    }
}

#[cfg(test)]
mod tests {
    use super::parse_approval_response;
    use super::permission_mode_bundle;
    use super::permission_mode_display_label;
    use super::permission_mode_to_policy;
    use codex_app_server_protocol::AskForApproval;
    use codex_protocol::protocol::ReviewDecision;
    use pretty_assertions::assert_eq;

    #[test]
    fn permission_mode_to_policy_maps_known_slugs() {
        assert_eq!(
            permission_mode_to_policy("plan"),
            Some(AskForApproval::UnlessTrusted)
        );
        assert_eq!(
            permission_mode_to_policy("default"),
            Some(AskForApproval::OnRequest)
        );
        assert_eq!(
            permission_mode_to_policy("bypassPermissions"),
            Some(AskForApproval::Never)
        );
    }

    #[test]
    fn permission_mode_to_policy_returns_none_for_unknown() {
        // Unknown slugs are silently ignored upstream (logged + dropped),
        // mirroring the existing "Unknown control" arm pattern.
        assert_eq!(permission_mode_to_policy(""), None);
        assert_eq!(permission_mode_to_policy("acceptEdits"), None);
        assert_eq!(permission_mode_to_policy("on-request"), None);
    }

    #[test]
    fn parse_approval_response_supports_terminal_labels() {
        assert_eq!(
            parse_approval_response("Yes, proceed (y)"),
            Some(ReviewDecision::Approved)
        );
        assert_eq!(
            parse_approval_response(
                "Yes, and don't ask again for commands that start with `git merge --no-ff` (p)"
            ),
            Some(ReviewDecision::ApprovedForSession)
        );
        assert_eq!(
            parse_approval_response("No, and tell Codex what to do differently (esc)"),
            Some(ReviewDecision::Abort)
        );
    }

    #[test]
    fn permission_mode_display_label_matches_catalog_labels() {
        // Labels must match the mobile agent_catalog so the chat feedback
        // ("Permissions updated to X") reads the same as the user's tap.
        assert_eq!(permission_mode_display_label("plan"), "Plan");
        assert_eq!(permission_mode_display_label("default"), "Default");
        assert_eq!(
            permission_mode_display_label("bypassPermissions"),
            "Full Access"
        );
    }

    #[test]
    fn permission_mode_display_label_falls_back_for_unknown() {
        // Unknown slugs should never reach the label fn (the parser arm
        // drops them via permission_mode_bundle returning None), but if
        // they do, surface a generic phrase rather than the raw slug.
        assert_eq!(permission_mode_display_label("auto"), "the selected mode");
        assert_eq!(permission_mode_display_label(""), "the selected mode");
    }

    #[test]
    fn permission_mode_bundle_keeps_full_access_profile() {
        // YOLO mode must include the danger-full-access active profile so
        // the canonical UpdateActivePermissionProfile arm flips both
        // sandbox AND approval policy mid-session. Earlier single-field
        // approach left the sandbox at spawn-time setting and writes
        // could still go through after approval.
        let bundle = permission_mode_bundle("bypassPermissions")
            .expect("bypassPermissions maps to a bundle");
        assert_eq!(bundle.approval, AskForApproval::Never);
        assert_eq!(
            bundle.active_profile.as_ref().map(|a| a.id.as_str()),
            Some(":danger-full-access")
        );
    }

    #[test]
    fn parse_approval_response_supports_legacy_labels() {
        assert_eq!(
            parse_approval_response("yes"),
            Some(ReviewDecision::Approved)
        );
        assert_eq!(
            parse_approval_response("always"),
            Some(ReviewDecision::ApprovedForSession)
        );
        assert_eq!(
            parse_approval_response("no, provide feedback"),
            Some(ReviewDecision::Abort)
        );
    }
}
