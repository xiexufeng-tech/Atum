use crate::api::schema::{AgentStatus, ResponseResult};
use crate::app::App;
use crate::codex_transcript::CodexChat;
use crate::terminal::TerminalRuntime;

use super::responses::{encode_error, encode_success};

impl App {
    pub(crate) fn handle_chat_snapshot(&self, id: String, pane: &str) -> String {
        let Some((ws, target)) = self.parse_pane_id(pane) else {
            return encode_error(id, "pane_not_found", format!("pane {pane} not found"));
        };
        let Some(pane) = self.state.workspaces[ws].pane_state(target) else {
            return encode_error(id, "pane_not_found", "pane was closed");
        };
        let Some(terminal) = self.state.terminals.get(&pane.attached_terminal_id) else {
            return encode_error(id, "pane_not_found", "terminal was closed");
        };
        let agent_status = crate::app::api_helpers::pane_agent_status(terminal.state, pane.seen);
        let runtime = self
            .state
            .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws, target);
        let chat = runtime.and_then(|runtime| self.project_chat(runtime, agent_status));
        let session_id = chat
            .as_ref()
            .and_then(|chat| runtime?.chat_history_id(&chat.binding));
        let revision = terminal
            .revision
            .saturating_add(runtime.map_or(0, TerminalRuntime::chat_revision));

        encode_success(
            id,
            ResponseResult::ChatSnapshot {
                chat: chat.map(Into::into),
                session_id,
                agent_status,
                revision,
            },
        )
    }

    /// The SDK and the desktop use the same native question, control and reply projection.
    pub(crate) fn project_chat(
        &self,
        runtime: &TerminalRuntime,
        agent_status: AgentStatus,
    ) -> Option<CodexChat> {
        use crate::codex_transcript::{ChatMessage, ChatProvider, ChatRole, TurnPreview};
        let (mut chat, preview) = runtime.codex_chat()?;
        let busy = matches!(agent_status, AgentStatus::Working | AgentStatus::Blocked);
        chat.control = Some(self.chat_control_state(
            runtime,
            chat.provider,
            busy || chat.thinking || chat.question.is_some(),
        ));
        let blocked = agent_status == AgentStatus::Blocked;
        // agy's transcript can end with a user message after cancellation.
        // Its live terminal also covers turns initiated from the left pane.
        let agy = chat.provider == ChatProvider::Antigravity;
        if agy {
            chat.thinking = agent_status == AgentStatus::Working
                || (chat.thinking && preview == TurnPreview::Inactive);
        }
        let activity = if chat.question.is_some() {
            None
        } else if blocked && (agy || chat.thinking) {
            Some("等待终端确认…".to_owned())
        } else if chat.thinking && preview == TurnPreview::PlainReply {
            chat.messages
                .last()
                .filter(|last| last.role == ChatRole::User && !last.text.trim().is_empty())
                .and_then(|last| runtime.chat_live_reply(chat.provider, &last.text))
        } else {
            None
        };
        chat.thinking &= !blocked && chat.question.is_none();
        if let Some(text) = activity {
            chat.messages.push(ChatMessage {
                role: ChatRole::Activity,
                images: Vec::new(),
                text,
            });
        }
        Some(chat)
    }
}
