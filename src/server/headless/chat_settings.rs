use super::*;
use crate::api::schema::{AgentControlKind as Kind, AgentControlState};
use crate::codex_transcript::ChatProvider;
use crate::terminal::TerminalId;

const SCAN_INTERVAL: Duration = Duration::from_millis(750);
const RETRY_DELAY: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(super) struct SettingsProbes {
    next_scan: Option<Instant>,
    attempts: HashMap<TerminalId, BindingAttempts>,
    waiting: HashMap<String, WaitingChat>,
}

struct WaitingChat {
    client_id: u64,
    request: protocol::CodexChatSubmit,
    input: Option<Instant>,
}

impl SettingsProbes {
    fn enqueue(&mut self, id: String, chat: WaitingChat) -> Option<WaitingChat> {
        if let Some(other) = self.waiting.get(&id) {
            let duplicate = other.client_id == chat.client_id
                && other.request.binding == chat.request.binding
                && other.request.request_id == chat.request.request_id
                && (chat.request.request_id != 0 || chat.request == other.request);
            return (!duplicate).then_some(chat);
        }
        self.waiting.insert(id, chat);
        None
    }

    fn ready_submits(&mut self, probe_pending: impl Fn(&str, &str) -> bool) -> Vec<WaitingChat> {
        self.waiting
            .extract_if(|id, chat| !probe_pending(id, &chat.request.binding))
            .map(|(_, chat)| chat)
            .collect()
    }

    pub(super) fn disconnect(&mut self, client_id: u64) {
        self.waiting.retain(|_, chat| chat.client_id != client_id);
    }
}

#[derive(Default)]
struct BindingAttempts {
    binding: String,
    reads: HashMap<Kind, (u8, Instant)>,
    projected_revision: Option<u64>,
}

impl BindingAttempts {
    fn bind(&mut self, binding: &str) {
        if self.binding != binding {
            *self = Self {
                binding: binding.into(),
                ..Self::default()
            };
        }
    }

    fn next(&self, missing: &[Kind], provider: ChatProvider, now: Instant) -> Option<Kind> {
        missing
            .iter()
            .copied()
            .filter(|kind| *kind != Kind::Permission || provider == ChatProvider::Codex)
            .find(|kind| {
                self.reads.get(kind).is_none_or(|&(attempts, last)| {
                    attempts < 2 && now.duration_since(last) >= RETRY_DELAY
                })
            })
    }

    fn started(&mut self, kind: Kind, now: Instant) {
        let attempt = self.reads.entry(kind).or_insert((0, now));
        attempt.0 += 1;
        attempt.1 = now;
    }
}

fn missing_settings(state: &AgentControlState) -> Vec<Kind> {
    let mut missing = Vec::new();
    // Codex and agy can report the current model with its effort in one dialog.
    if state.effort.is_none() && state.effort_supported {
        missing.push(Kind::Effort);
    }
    if state.model.is_none() {
        missing.push(Kind::Model);
    }
    if state.permission.is_none() {
        missing.push(Kind::Permission);
    }
    missing
}

impl HeadlessServer {
    pub(super) fn accept_chat_submit(
        &mut self,
        client_id: u64,
        request: protocol::CodexChatSubmit,
    ) {
        if request.answer.is_none()
            && valid_chat_text(&request.text, !request.images.is_empty())
            && request.images.len() <= protocol::MAX_CHAT_ATTACHMENTS
        {
            if let Some((id, input)) = self.waiting_chat_target(client_id, &request) {
                if let Some(chat) = self.chat_settings.enqueue(
                    id,
                    WaitingChat {
                        client_id,
                        request,
                        input,
                    },
                ) {
                    self.chat_receipt(
                        client_id,
                        chat.request,
                        Some("本会话已有消息等待发送。".into()),
                    );
                }
                return;
            }
        }
        self.deliver_chat_submit(client_id, request);
    }

    fn waiting_chat_target(
        &self,
        client_id: u64,
        request: &protocol::CodexChatSubmit,
    ) -> Option<(String, Option<Instant>)> {
        let (ws, pane_id) = self.app.parse_pane_id(&request.pane_id)?;
        let id = self.app.state.workspaces[ws].terminal_id(pane_id)?;
        if !self
            .app
            .startup_probe_pending(id.as_str(), &request.binding)
            && !self
                .chat_settings
                .waiting
                .get(id.as_str())
                .is_some_and(|chat| chat.request.binding == request.binding)
        {
            return None;
        }
        let runtime = self.chat_target(client_id, request).ok()?;
        Some((id.to_string(), runtime.chat_input_time()))
    }

    fn finish_waiting_chat(&mut self, chat: WaitingChat) {
        let result = self
            .chat_target(chat.client_id, &chat.request)
            .and_then(|runtime| {
                if runtime.chat_input_time() == chat.input {
                    Ok(())
                } else {
                    Err("原生输入已变化，请确认草稿后重试。".into())
                }
            });
        match result {
            Ok(()) => self.deliver_chat_submit(chat.client_id, chat.request),
            Err(error) => self.chat_receipt(chat.client_id, chat.request, Some(error)),
        }
    }

    fn deliver_chat_submit(&mut self, client_id: u64, mut request: protocol::CodexChatSubmit) {
        if request.images.is_empty() {
            let error = self.submit_codex_chat(client_id, &request).err();
            self.chat_receipt(client_id, request, error);
        } else {
            match self.start_chat_images(client_id, &mut request) {
                Ok(pending) => self.poll_chat_images(client_id, request, pending),
                Err(error) => self.chat_receipt(client_id, request, Some(error)),
            }
        }
    }

    pub(super) fn probe_visible_chat_settings(&mut self, now: Instant) -> bool {
        if self.handoff_in_progress || self.shutting_down {
            return false;
        }
        let ready = self
            .chat_settings
            .ready_submits(|terminal, binding| self.app.startup_probe_pending(terminal, binding));
        for chat in ready {
            self.finish_waiting_chat(chat);
        }
        if self.chat_settings.next_scan.is_some_and(|next| now < next) {
            return false;
        }
        self.chat_settings.next_scan = Some(now + SCAN_INTERVAL);
        self.chat_settings
            .attempts
            .retain(|id, _| self.app.state.terminals.contains_key(id));

        let mut targets = Vec::new();
        for (&client_id, client) in &self.clients {
            if !client.is_active_shell_client()
                || (self.app.state.popup_pane.is_some()
                    && self.popup_owner_tab_id == self.shell_tab_id_for_client(client_id))
            {
                continue;
            }
            let (Some(surface), Some(snapshot)) = (
                client.render_state.last_pane_surface(),
                client.shell_snapshot.as_ref(),
            ) else {
                continue;
            };
            if surface.projection_revision != snapshot.revision || surface.popup.is_some() {
                continue;
            }
            for pane in &surface.panes {
                if crate::ui::published_codex_chat_rect(pane).is_none() {
                    continue;
                }
                let Some(chat) = snapshot
                    .panes
                    .iter()
                    .find(|p| p.pane_id == pane.pane_id)
                    .and_then(|p| p.codex_chat.as_ref())
                else {
                    continue;
                };
                let Some(control) = chat.control.as_ref() else {
                    continue;
                };
                if chat.thinking || chat.question.is_some() || control.approval.is_some() {
                    continue;
                }
                let missing = missing_settings(control);
                if missing.is_empty() || self.chat_file_bindings.contains(&chat.binding) {
                    continue;
                }
                let Some((ws, pane_id)) = self.app.parse_pane_id(&pane.pane_id) else {
                    continue;
                };
                if !self.shell_client_views_pane(client_id, ws, pane_id) {
                    continue;
                }
                if let Some(id) = self.app.state.workspaces[ws].terminal_id(pane_id) {
                    targets.push((id.clone(), chat.binding.clone(), missing));
                }
            }
        }
        let mut refresh = false;
        for (id, binding, missing) in targets {
            if self.app.control_pending(id.as_str())
                || self.terminal_attach_owners.contains_key(id.as_str())
            {
                continue;
            }
            let Some(runtime) = self.app.terminal_runtimes.get(&id) else {
                continue;
            };
            if runtime.native_binding().as_deref() != Some(&binding)
                || runtime
                    .chat_input_time()
                    .is_some_and(|input| now.saturating_duration_since(input) < SCAN_INTERVAL)
            {
                continue;
            }
            let provider = ChatProvider::from_binding(&binding);
            let attempts = self.chat_settings.attempts.entry(id.clone()).or_default();
            attempts.bind(&binding);
            // A retained PTY update can draw a footer without replacing the Chat projection.
            let revision = runtime.chat_revision();
            if attempts.projected_revision != Some(revision) {
                attempts.projected_revision = Some(revision);
                let live = self.app.chat_control_state(runtime, provider, false);
                let live_missing = missing_settings(&live);
                if missing.iter().any(|kind| !live_missing.contains(kind)) {
                    refresh = true;
                    continue;
                }
            }
            if let Some(kind) = attempts.next(&missing, provider, now) {
                if self
                    .app
                    .start_native_settings_probe(id.as_str(), &binding, kind)
                {
                    attempts.started(kind, now);
                }
            }
        }
        refresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queued_submit_rechecks_binding_before_delivery_and_returns_original_receipt() {
        let mut server = super::super::tests::test_headless_server();
        let workspace = crate::workspace::Workspace::test_new("queued");
        let pane = workspace.tabs[0].root_pane;
        let id = workspace.terminal_id(pane).unwrap().clone();
        let (runtime, mut input) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        server.app.terminal_runtimes.insert(id.clone(), runtime);
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.ensure_test_terminals();
        let (writer, receipts, _renders) = super::super::tests::test_client_writer();
        server.clients.insert(
            4,
            ClientConnection::new(
                (80, 24),
                Default::default(),
                1,
                RenderEncoding::SemanticFrame,
                Some(writer),
            ),
        );
        let request = protocol::CodexChatSubmit {
            pane_id: server.app.public_pane_id(0, pane).unwrap(),
            binding: "previous session".into(),
            text: "first prompt".into(),
            request_id: 42,
            images: Vec::new(),
            answer: None,
        };
        assert!(server.shell_client_views_pane(4, 0, pane));
        assert!(server
            .chat_settings
            .enqueue(
                id.to_string(),
                WaitingChat {
                    client_id: 4,
                    input: None,
                    request: request.clone(),
                },
            )
            .is_none());
        server.probe_visible_chat_settings(Instant::now());
        let receipt = receipts.recv_timeout(Duration::from_secs(2)).unwrap();
        let ServerMessage::EndpointControl { kind, data } =
            protocol::read_message(&mut receipt.as_slice(), MAX_FRAME_SIZE).unwrap()
        else {
            panic!("expected Chat receipt")
        };
        assert_eq!(kind, protocol::CODEX_CHAT_RESULT);
        let result: protocol::CodexChatResult = serde_json::from_str(&data).unwrap();
        assert_eq!(result.request, request);
        assert!(result.error.is_some());
        assert!(input.try_recv().is_err());
        assert!(server.chat_settings.waiting.is_empty());
    }

    #[test]
    fn first_submit_waits_once_for_its_probe_and_keeps_its_receipt_and_attachments() {
        let mut settings = SettingsProbes::default();
        let queued = |client_id, request_id| WaitingChat {
            client_id,
            input: None,
            request: protocol::CodexChatSubmit {
                request_id,
                pane_id: "pane_1".into(),
                binding: "session-a".into(),
                text: "first".into(),
                answer: None,
                images: vec![protocol::ChatAttachmentUpload {
                    name: "notes.txt".into(),
                    data_base64: "YWJj".into(),
                    kind: protocol::ChatAttachmentKind::File,
                }],
            },
        };
        assert!(settings.enqueue("t1".into(), queued(1, 7)).is_none());
        assert!(settings.enqueue("t1".into(), queued(1, 7)).is_none());
        let rejected = settings.enqueue("t1".into(), queued(2, 9)).unwrap();
        assert_eq!((rejected.client_id, rejected.request.request_id), (2, 9));
        assert!(settings.enqueue("t2".into(), queued(2, 8)).is_none());
        settings.disconnect(2);
        assert!(settings
            .ready_submits(|id, binding| id == "t1" && binding == "session-a")
            .is_empty());
        let mut ready = settings.ready_submits(|_, _| false);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready.pop().unwrap().request, queued(1, 7).request);
        assert!(settings.ready_submits(|_, _| false).is_empty());
    }

    #[test]
    fn settings_reads_do_not_repeat_unsupported_dialogs_or_block_other_fields() {
        let mut attempts = BindingAttempts::default();
        let now = Instant::now();
        let missing = [Kind::Effort, Kind::Model, Kind::Permission];
        let provider = ChatProvider::Codex;
        attempts.bind("first");
        assert_eq!(attempts.next(&missing, provider, now), Some(Kind::Effort));
        attempts.started(Kind::Effort, now);
        assert_eq!(attempts.next(&missing, provider, now), Some(Kind::Model));
        let retry = now + RETRY_DELAY;
        assert_eq!(attempts.next(&missing, provider, retry), Some(Kind::Effort));
        attempts.started(Kind::Effort, retry);
        assert_eq!(
            attempts.next(&[Kind::Effort], provider, retry + RETRY_DELAY),
            None
        );
        attempts.bind("second");
        assert_eq!(
            attempts.next(&[Kind::Effort], provider, retry),
            Some(Kind::Effort)
        );
    }

    #[test]
    fn settings_reads_request_only_missing_native_values() {
        let mut state: AgentControlState = serde_json::from_value(serde_json::json!({
            "provider": "Codex", "effort_supported": true, "model": "gpt"
        }))
        .unwrap();
        assert_eq!(missing_settings(&state), [Kind::Effort, Kind::Permission]);
        state.effort = Some("high".into());
        let missing = missing_settings(&state);
        let attempts = BindingAttempts::default();
        assert!(attempts
            .next(&missing, ChatProvider::Antigravity, Instant::now())
            .is_none());
        assert!(attempts
            .next(&missing, ChatProvider::Claude, Instant::now())
            .is_none());
        state.permission = Some("Default".into());
        assert!(missing_settings(&state).is_empty());
    }
}
