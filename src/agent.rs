//! Blocking local agent API for native clients. All returned data is owned.
//!
//! An [`AgentSession`] pins the chat binding observed during discovery. Obtain
//! a new handle after the native CLI switches conversations or restarts.
mod chat;
mod client;
mod subscription;

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub use crate::agent_history::{HistoryImage, HistoryMessage, HistoryPage, HistorySession};
pub use crate::api::schema::{
    AgentControlKind as ControlKind, AgentControlMenu as ControlMenu,
    AgentControlOption as ControlOption, AgentControlState as ControlState,
};
pub use crate::codex_transcript::{ChatImage, ChatMessage, ChatProvider as Provider, ChatRole};
pub use chat::{Chat, ChatOption, ChatQuestion};
pub use client::{AgentClient, AgentSession, RunResult};
pub use subscription::{Subscription, SubscriptionEvent};

impl Provider {
    pub fn command(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Antigravity => "agy",
        }
    }

    pub(crate) fn from_command(name: &str) -> Option<Self> {
        match name {
            "codex" => Some(Self::Codex),
            "claude" => Some(Self::Claude),
            "agy" => Some(Self::Antigravity),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunOptions {
    pub provider: Provider,
    pub cwd: PathBuf,
    pub prompt: Option<String>,
    pub attachments: Vec<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
}

impl RunOptions {
    pub fn new(provider: Provider, cwd: impl Into<PathBuf>) -> Self {
        Self {
            provider,
            cwd: cwd.into(),
            prompt: None,
            attachments: Vec::new(),
            model: None,
            effort: None,
            permission_mode: None,
        }
    }
}

/// Managed IDs remain valid after stop. Pane IDs refer to a local server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionId {
    Managed(String),
    Pane(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: SessionId,
    pub provider: Provider,
    pub pane_id: String,
    pub workspace_id: Option<String>,
    pub workspace_label: Option<String>,
    pub tab_id: Option<String>,
    pub tab_label: Option<String>,
    pub title: Option<String>,
    pub cwd: Option<PathBuf>,
    /// Native transcript ID, when the provider has created one.
    pub native_session_id: Option<String>,
    /// Opaque identifier used by the daemon to reject stale actions.
    pub binding: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionState {
    Idle,
    Working,
    Blocked,
    Done,
    Unknown,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub session: SessionInfo,
    pub revision: u64,
    pub state: SessionState,
    pub chat: Option<Chat>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Error {
    pub code: String,
    pub message: String,
}

impl Error {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::new("io_error", err.to_string())
    }
}

impl From<crate::cli::managed::Error> for Error {
    fn from(err: crate::cli::managed::Error) -> Self {
        Self {
            code: err.code,
            message: err.message,
        }
    }
}
