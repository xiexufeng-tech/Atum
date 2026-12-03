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

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct CodexChatAnswer {
    pub question_id: String,
    pub option: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct CodexChatSubmit {
    pub pane_id: String,
    pub binding: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<CodexChatAnswer>,
}

impl CodexChatSubmit {
    pub(crate) fn to_message(&self) -> ClientMessage {
        ClientMessage::EndpointControl {
            kind: CODEX_CHAT_SUBMIT.into(),
            data: serde_json::to_string(self).expect("serialize Codex chat input"),
        }
    }
}

pub(crate) fn codex_chat_submit(pane_id: String, binding: String, text: String) -> ClientMessage {
    CodexChatSubmit {
        pane_id,
        binding,
        text,
        answer: None,
    }
    .to_message()
}

pub(crate) fn codex_chat_answer(
    pane_id: String,
    binding: String,
    answer: CodexChatAnswer,
) -> ClientMessage {
    CodexChatSubmit {
        pane_id,
        binding,
        text: String::new(),
        answer: Some(answer),
    }
    .to_message()
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct CodexChatResult {
    pub request: CodexChatSubmit,
    pub error: Option<String>,
}
