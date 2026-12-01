//! Shared wire protocol and presentation encoding code.

pub mod endpoint;
pub(crate) mod render_ansi;
pub(crate) mod surface_delta;
pub(crate) mod surface_reuse;
pub(crate) mod surface_scroll;
mod wire;

pub use wire::*;

pub(crate) const CODEX_CHAT_SUBMIT: &str = "chat.codex.submit.v1";
pub(crate) const CODEX_CHAT_RESULT: &str = "chat.codex.result.v1";
pub(crate) const MAX_CHAT_INPUT: usize = 64 * 1024;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct CodexChatSubmit {
    pub pane_id: String,
    pub binding: String,
    pub text: String,
}

pub(crate) fn codex_chat_submit(pane_id: String, binding: String, text: String) -> ClientMessage {
    let request = CodexChatSubmit {
        pane_id,
        binding,
        text,
    };
    ClientMessage::EndpointControl {
        kind: CODEX_CHAT_SUBMIT.into(),
        data: serde_json::to_string(&request).expect("serialize Codex chat input"),
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct CodexChatResult {
    pub request: CodexChatSubmit,
    pub error: Option<String>,
}
