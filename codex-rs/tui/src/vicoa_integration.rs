use codex_core::vicoa_client::VicoaClient;
use codex_protocol::config_types::CollaborationModeMask;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use tokio::task::JoinHandle;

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

#[derive(Debug, Clone, Copy)]
pub(crate) enum ApprovalKind {
    Exec,
    Patch,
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
        client.start_polling(move |text: String| {
            // Resolution rules (mirrors vicoa.claude_code._process_queued_message):
            // - Yes/Always/No labels (or "1"/"2"/"3", case-insensitive) when an
            //   approval is pending → resolve the modal with the matched decision.
            // - Free-form text when an approval is pending → Abort the modal AND
            //   forward the text as a fresh user message (don't drop the user's
            //   instructions). Python wrapper does Esc-then-forward; the Rust
            //   path achieves the same effect by sending Abort, which cancels
            //   the current turn, then submitting the text as the next turn.
            // - Anything else → submit as a normal user turn.
            let pending_decision = parse_approval_response(&text);
            let pending_kind = pending.lock().ok().and_then(|mut q| q.pop_front());
            match (pending_decision, pending_kind) {
                (Some(decision), Some(_)) => {
                    app_event_tx.send(AppEvent::ResolveApproval { decision });
                    return;
                }
                (None, Some(_)) => {
                    // Free-form reply with a pending approval: abort the modal
                    // first so Codex stops the current turn, then submit the
                    // text so the user's instructions reach the model.
                    app_event_tx.send(AppEvent::ResolveApproval {
                        decision: codex_protocol::protocol::ReviewDecision::Abort,
                    });
                    // fall through to submit text below
                }
                (Some(_), None) | (None, None) => {
                    // Either a Yes/No-shaped reply with no modal up (treat as
                    // fresh user input) or genuinely free-form text — submit
                    // it as a normal user turn below.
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
    pub fn send_exec_approval_request(
        &mut self,
        request_id: String,
        command: Vec<String>,
        reason: Option<String>,
    ) {
        let approval_msg =
            crate::vicoa_format::format_exec_approval_request(&command, reason.as_deref());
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

#[cfg(test)]
mod tests {
    use super::parse_approval_response;
    use codex_protocol::protocol::ReviewDecision;
    use pretty_assertions::assert_eq;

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
