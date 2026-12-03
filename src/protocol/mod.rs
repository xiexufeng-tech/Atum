//! Shared wire protocol and presentation encoding code.

pub mod endpoint;
pub(crate) mod render_ansi;
pub(crate) mod surface_delta;
pub(crate) mod surface_reuse;
pub(crate) mod surface_scroll;
mod wire;

pub use wire::*;

pub(crate) const CODEX_CHAT_SUBMIT: &str = "chat.codex.submit.v1";
pub(crate) const CHAT_IMAGE_SUBMIT: &str = "chat.images.submit.v1";
pub(crate) const CHAT_ATTACHMENT_SUBMIT: &str = "chat.attachments.submit.v1";
pub(crate) const MAX_CHAT_ATTACHMENTS: usize = 4;

pub(crate) fn next_chat_request_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub(crate) const CODEX_CHAT_RESULT: &str = "chat.codex.result.v1";
pub(crate) const MAX_CHAT_INPUT: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChatAttachmentKind {
    #[default]
    Image,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ChatAttachmentUpload {
    #[serde(default)]
    pub kind: ChatAttachmentKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub data_base64: String,
}

pub(crate) fn validate_attachment_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty()
        || name.len() > 255
        || matches!(name, "." | "..")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Err("附件名称无效。");
    }
    #[cfg(windows)]
    if name.contains([':', '<', '>', '"', '|', '?', '*'])
        || name.ends_with(['.', ' '])
        || std::path::Path::new(name).file_name() != Some(std::ffi::OsStr::new(name))
        || {
            let stem = name
                .split('.')
                .next()
                .unwrap_or_default()
                .trim_end()
                .to_ascii_uppercase();
            matches!(
                stem.as_str(),
                "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
            ) || ["COM", "LPT"].iter().any(|prefix| {
                stem.strip_prefix(*prefix)
                    .is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n))
            })
        }
    {
        return Err("当前主机不支持该附件名称。");
    }
    Ok(())
}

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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ChatAttachmentUpload>,
    #[serde(default)]
    pub request_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<CodexChatAnswer>,
}

impl CodexChatSubmit {
    pub(crate) fn to_message(&self) -> ClientMessage {
        ClientMessage::EndpointControl {
            kind: if self.images.is_empty() {
                CODEX_CHAT_SUBMIT
            } else if self
                .images
                .iter()
                .any(|upload| upload.kind == ChatAttachmentKind::File)
            {
                CHAT_ATTACHMENT_SUBMIT
            } else {
                CHAT_IMAGE_SUBMIT
            }
            .into(),
            data: serde_json::to_string(self).expect("serialize Codex chat input"),
        }
    }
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
        images: Vec::new(),
        request_id: 0,
        answer: Some(answer),
    }
    .to_message()
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct CodexChatResult {
    pub request: CodexChatSubmit,
    pub error: Option<String>,
}
