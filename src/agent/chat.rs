use super::{ChatMessage, ControlState, Provider};
use crate::codex_transcript::CodexChat;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChatOption {
    pub label: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChatQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<ChatOption>,
    pub multi_select: bool,
    pub checked: Vec<usize>,
    pub custom_option: Option<usize>,
    pub advance_option: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Chat {
    pub provider: Provider,
    pub binding: String,
    pub messages: Vec<ChatMessage>,
    pub control: Option<ControlState>,
    pub question: Option<ChatQuestion>,
    pub thinking: bool,
    pub supports_image_input: bool,
    pub supports_file_input: bool,
}

impl From<CodexChat> for Chat {
    fn from(source: CodexChat) -> Self {
        Self {
            provider: source.provider,
            binding: source.binding,
            messages: source.messages,
            control: source.control,
            question: source.question.map(|q| ChatQuestion {
                id: q.id,
                header: q.header,
                question: q.question,
                options: q
                    .options
                    .into_iter()
                    .map(|option| ChatOption {
                        label: option.label,
                        description: option.description,
                    })
                    .collect(),
                multi_select: q.multi_select,
                checked: q.checked,
                custom_option: q.custom_option,
                advance_option: q.advance_option,
            }),
            thinking: source.thinking,
            supports_image_input: source.supports_image_input,
            supports_file_input: source.supports_file_input,
        }
    }
}
