use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChatSendParams {
    pub pane_id: String,
    pub binding: String,
    pub text: String,
    #[serde(default)]
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChatAnswerParams {
    pub pane_id: String,
    pub binding: String,
    pub question_id: String,
    pub option: usize,
    #[serde(default)]
    pub custom_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChatHistoryReadParams {
    pub provider: String,
    pub session_id: String,
    pub before: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChatStopParams {
    pub pane_id: String,
    pub binding: String,
}
