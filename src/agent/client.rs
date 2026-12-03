use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::{
    Chat, ControlKind, ControlMenu, ControlState, Error, HistoryPage, HistorySession, Provider,
    RunOptions, SessionId, SessionInfo, SessionState, Snapshot, Subscription,
};
use crate::api::client::{ApiClient, ApiClientError, ConnectionTarget};
use crate::api::schema::{
    AgentControlApproveParams, AgentControlOptionsParams, AgentControlSetParams, AgentStatus,
    ChatAnswerParams, ChatHistoryReadParams, ChatSendParams, ChatStopParams, EmptyParams, Method,
    PaneTarget, Request, ResponseResult,
};
use crate::cli::managed::{self, runtime};

/// Client for the configured local daemon and local managed sessions.
/// The executable is used only when launching a dedicated managed daemon.
#[derive(Clone, Debug)]
pub struct AgentClient {
    executable: PathBuf,
    local: ApiClient,
}

#[derive(Clone, Debug)]
pub struct AgentSession {
    client: ApiClient,
    info: SessionInfo,
}

#[derive(Clone, Debug)]
pub struct RunResult {
    pub session: AgentSession,
    /// A pending startup permission change can require an explicit approval.
    pub approval: Option<ControlMenu>,
    pub prompt_submitted: bool,
}

impl AgentClient {
    /// Use a matching Debug or Release Atum binary for newly managed sessions.
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            local: ApiClient::for_target(ConnectionTarget::SocketPath(crate::api::socket_path())),
        }
    }

    /// Select a local API socket for pane discovery.
    pub fn with_socket_path(mut self, socket: impl Into<PathBuf>) -> Self {
        self.local = ApiClient::for_target(ConnectionTarget::SocketPath(socket.into()));
        self
    }

    /// List supported local pane agents and published managed sessions, including
    /// stopped sessions. A missing local daemon contributes no pane agents.
    pub fn list_sessions(&self) -> Result<Vec<AgentSession>, Error> {
        let mut sessions = Vec::new();
        match self.local.request(Request {
            id: "agent-sdk:list".into(),
            method: Method::SessionSnapshot(EmptyParams {}),
        }) {
            Ok(response) => {
                let ResponseResult::SessionSnapshot { snapshot } = response.result else {
                    return Err(unexpected());
                };
                for agent in &snapshot.agents {
                    let Some(provider) = agent.agent.as_deref().and_then(Provider::from_command)
                    else {
                        continue;
                    };
                    let info = SessionInfo {
                        id: SessionId::Pane(agent.pane_id.clone()),
                        provider,
                        pane_id: agent.pane_id.clone(),
                        workspace_id: Some(agent.workspace_id.clone()),
                        workspace_label: snapshot
                            .workspaces
                            .iter()
                            .find(|w| w.workspace_id == agent.workspace_id)
                            .map(|w| w.label.clone()),
                        tab_id: Some(agent.tab_id.clone()),
                        tab_label: snapshot
                            .tabs
                            .iter()
                            .find(|t| t.tab_id == agent.tab_id)
                            .map(|t| t.label.clone()),
                        title: agent.title.clone().or_else(|| agent.name.clone()),
                        cwd: agent
                            .foreground_cwd
                            .as_ref()
                            .or(agent.cwd.as_ref())
                            .map(PathBuf::from),
                        native_session_id: None,
                        binding: None,
                    };
                    match AgentSession::bind(self.local.clone(), info) {
                        Ok(handle) => sessions.push(handle),
                        Err(err)
                            if matches!(
                                err.code.as_str(),
                                "pane_not_found" | "agent_not_found" | "stale_binding"
                            ) =>
                        {
                            continue
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            Err(ApiClientError::Io(err)) if crate::cli::server_not_running_error(&err) => {}
            Err(err) => return Err(err.into()),
        }
        for id in managed_ids()? {
            match self.open_managed(&id) {
                Ok(handle) => {
                    if handle.client.socket_path() == self.local.socket_path() {
                        // A host launched inside a managed pane inherits that daemon's socket.
                        sessions.retain(|listed| {
                            listed.info.id != SessionId::Pane(handle.info.pane_id.clone())
                        });
                    }
                    sessions.push(handle);
                }

                Err(err) if err.code == "session_not_found" => continue,
                Err(err) => return Err(err),
            }
        }
        Ok(sessions)
    }

    /// Reopen a published managed ID, binding to its currently running native chat.
    pub fn open_managed(&self, id: &str) -> Result<AgentSession, Error> {
        AgentSession::managed(&mut runtime::Session::open(id)?)
    }

    /// Launch a dedicated background agent. Inspect `approval` and `prompt_submitted`
    /// before deciding whether to send an initial prompt after a startup approval.
    pub fn run(&self, options: RunOptions) -> Result<RunResult, Error> {
        let has_prompt = options.prompt.is_some() || !options.attachments.is_empty();
        let (managed, startup) = managed::launch(options, &self.executable)?;
        Self::finish_launch(managed, startup, has_prompt)
    }

    pub(crate) fn finish_launch(
        mut managed: runtime::Session,
        startup: managed::Startup,
        has_prompt: bool,
    ) -> Result<RunResult, Error> {
        // The native monitor may observe a ready composer before it publishes
        // the first bound chat. A returned session must already accept bound actions.
        let deadline = Instant::now() + Duration::from_secs(5);
        let session = loop {
            let handle = AgentSession::managed(&mut managed)?;
            if handle.info.binding.is_some() && managed.running()? {
                break handle;
            }
            if !managed.running()? {
                return Err(Error::new(
                    "stopped",
                    "The agent daemon exited during startup",
                ));
            }
            if Instant::now() >= deadline {
                return Err(Error::new(
                    "agent_not_ready",
                    "The agent did not publish a chat binding",
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let result = RunResult {
            session,
            prompt_submitted: has_prompt && startup.approval.is_none(),
            approval: startup.approval,
        };
        managed.publish()?;
        Ok(result)
    }

    /// List native transcripts observed in this Atum profile, including stopped sessions.
    pub fn history_sessions(&self) -> Result<Vec<HistorySession>, Error> {
        match request(&self.local, Method::ChatHistoryList(EmptyParams {})) {
            Ok(ResponseResult::ChatHistoryList { sessions }) => Ok(sessions),
            Ok(_) => Err(unexpected()),
            Err(err)
                if err.code == "server_not_running"
                    && self.local.socket_path() == crate::api::socket_path() =>
            {
                crate::agent_history::list().map_err(history_error)
            }
            Err(err) => Err(err),
        }
    }

    pub fn history(
        &self,
        provider: Provider,
        native_session_id: &str,
        before: Option<&str>,
        limit: usize,
    ) -> Result<HistoryPage, Error> {
        read_history(
            &self.local,
            self.local.socket_path() == crate::api::socket_path(),
            provider,
            native_session_id,
            before,
            limit,
        )
    }
}

fn managed_ids() -> Result<Vec<String>, Error> {
    use crate::session::managed::{sessions_dir, valid_id, PUBLISHED_MARKER};
    let entries = match fs::read_dir(sessions_dir()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if valid_id(&id)
            && entry.file_type()?.is_dir()
            && entry.path().join(PUBLISHED_MARKER).try_exists()?
        {
            ids.push(id);
        }
    }
    ids.sort();
    Ok(ids)
}

impl AgentSession {
    fn managed(managed: &mut runtime::Session) -> Result<Self, Error> {
        let provider = Provider::from_command(managed.provider())
            .ok_or_else(|| Error::new("unsupported_agent", managed.provider()))?;
        let info = SessionInfo {
            id: SessionId::Managed(managed.id().into()),
            provider,
            pane_id: managed.pane_id().unwrap_or_default().into(),
            workspace_id: None,
            workspace_label: None,
            tab_id: None,
            tab_label: None,
            title: None,
            cwd: Some(managed.cwd().into()),
            native_session_id: cached_native_id(managed),
            binding: None,
        };
        let client = managed.client();
        if managed.is_stopped() || !managed.running()? {
            let mut info = info;
            info.binding = managed.chat_binding().map(str::to_owned);
            if let Some(binding) = &info.binding {
                info.native_session_id = managed.native_id_for_binding(binding).map(str::to_owned);
                if info.native_session_id.is_none() {
                    info.native_session_id = indexed_native_id(&info)?;
                }
            }
            return Ok(Self { client, info });
        }
        let handle = Self::bind(client, info)?;
        if let Some(binding) = &handle.info.binding {
            managed.cache_binding(binding, handle.info.native_session_id.as_deref())?;
        }
        Ok(handle)
    }

    fn bind(client: ApiClient, mut info: SessionInfo) -> Result<Self, Error> {
        let live = live_chat(&client, &info.pane_id)?;
        if let Some(chat) = live.chat {
            if chat.provider != info.provider {
                return Err(stale_binding());
            }
            info.binding = Some(chat.binding);
        }
        // A cached ID may still identify an earlier native conversation.
        info.native_session_id = live.session_id;
        Ok(Self { client, info })
    }

    /// Identity and metadata observed when this handle was acquired.
    pub fn info(&self) -> &SessionInfo {
        &self.info
    }

    pub fn snapshot(&self) -> Result<Snapshot, Error> {
        if let SessionId::Managed(id) = &self.info.id {
            let managed = runtime::Session::open(id)?;
            if managed.is_stopped() || !managed.running()? {
                let mut session = self.info.clone();
                if session.native_session_id.is_none() {
                    session.native_session_id = session
                        .binding
                        .as_deref()
                        .and_then(|binding| managed.native_id_for_binding(binding))
                        .map(str::to_owned);
                    if session.native_session_id.is_none() {
                        session.native_session_id = indexed_native_id(&session)?;
                    }
                }
                return Ok(Snapshot {
                    session,
                    state: SessionState::Stopped,
                    revision: 0,
                    chat: None,
                });
            }
        }
        let live = live_chat(&self.client, &self.info.pane_id)?;
        if self.info.binding.as_deref() != live.chat.as_ref().map(|chat| chat.binding.as_str()) {
            return Err(stale_binding());
        }
        let mut session = self.info.clone();
        session.native_session_id = live.session_id;
        let state = match live.status {
            AgentStatus::Idle => SessionState::Idle,
            AgentStatus::Working => SessionState::Working,
            AgentStatus::Done => SessionState::Done,
            AgentStatus::Blocked => SessionState::Blocked,
            AgentStatus::Unknown => SessionState::Unknown,
        };
        Ok(Snapshot {
            session,
            state,
            chat: live.chat,
            revision: live.revision,
        })
    }

    /// Capture the baseline now. Dropping the subscription leaves the agent running.
    pub fn subscribe(&self) -> Result<Subscription, Error> {
        Subscription::new(self.clone())
    }

    /// Read the latest page, or the page preceding a previously returned cursor.
    /// Rows are ordered oldest to newest within each page.
    pub fn history(&self, before: Option<&str>, limit: usize) -> Result<HistoryPage, Error> {
        let local_archive = matches!(self.info.id, SessionId::Managed(_))
            || self.client.socket_path() == crate::api::socket_path();
        let id = if let Some(id) = &self.info.native_session_id {
            id.clone()
        } else {
            let indexed = if local_archive {
                indexed_native_id(&self.info)?
            } else {
                None
            };
            if let Some(id) = indexed {
                id
            } else {
                self.snapshot()?.session.native_session_id.ok_or_else(|| {
                    Error::new(
                        "history_unavailable",
                        "The native transcript ID is unavailable",
                    )
                })?
            }
        };
        read_history(
            &self.client,
            local_archive,
            self.info.provider,
            &id,
            before,
            limit,
        )
    }

    /// Submit one message. A successful return acknowledges input submission.
    /// Read the reply from a snapshot or subscription.
    pub fn send(&self, text: impl Into<String>, attachments: Vec<PathBuf>) -> Result<(), Error> {
        let params = ChatSendParams {
            pane_id: self.info.pane_id.clone(),
            binding: self.binding()?.into(),
            text: text.into(),
            paths: managed::validate_attachments(attachments)?,
        };
        self.acknowledge(Method::ChatSend(params))
    }

    /// Choose a zero-based option from the current question. Use its ID from the snapshot.
    /// Supply custom text only for the option identified by `custom_option`.
    pub fn answer(
        &self,
        question_id: &str,
        option: usize,
        custom_text: Option<String>,
    ) -> Result<(), Error> {
        self.acknowledge(Method::ChatAnswer(ChatAnswerParams {
            pane_id: self.info.pane_id.clone(),
            binding: self.binding()?.into(),
            question_id: question_id.into(),
            option,
            custom_text,
        }))
    }

    /// Query the native session for its current options and menu token.
    pub fn options(&self, kind: ControlKind) -> Result<ControlState, Error> {
        self.control(Method::AgentControlOptions(AgentControlOptionsParams {
            target: self.info.pane_id.clone(),
            binding: Some(self.binding()?.into()),
            kind,
        }))
    }

    /// Apply an option using the token returned by the same native menu.
    /// Apply one value from the specified menu. Requery options if its token has expired.
    pub fn set(&self, kind: ControlKind, token: &str, value: &str) -> Result<ControlState, Error> {
        self.control(Method::AgentControlSet(AgentControlSetParams {
            target: self.info.pane_id.clone(),
            binding: Some(self.binding()?.into()),
            kind,
            token: token.into(),
            value: value.into(),
        }))
    }

    /// Respond to an approval using the exact token and option value from the snapshot.
    pub fn approve(&self, token: &str, choice: &str) -> Result<ControlState, Error> {
        self.control(Method::AgentControlApprove(AgentControlApproveParams {
            target: self.info.pane_id.clone(),
            binding: Some(self.binding()?.into()),
            token: token.into(),
            value: choice.into(),
        }))
    }

    /// Stop the managed daemon if it still hosts this conversation. Repeated
    /// calls after shutdown succeed. A replaced native binding is rejected.
    pub fn stop(&self) -> Result<(), Error> {
        let SessionId::Managed(id) = &self.info.id else {
            return Err(Error::new(
                "not_managed",
                "Only managed sessions own a dedicated daemon",
            ));
        };
        let mut session = runtime::Session::open(id)?;
        if session.is_stopped() {
            return Ok(());
        }
        if session.running()? {
            let binding = self.binding()?;
            managed::cache_before_stop(&mut session)?;
            // Validation and admission of shutdown must happen on the same
            // daemon turn. A snapshot check followed by server.stop races /new.
            match request(
                &session.client(),
                Method::ChatStop(ChatStopParams {
                    pane_id: self.info.pane_id.clone(),
                    binding: binding.to_owned(),
                }),
            ) {
                Ok(ResponseResult::Ok {}) => (),
                Ok(_) => return Err(unexpected()),
                Err(err) => return Err(err),
            }
        }
        session.wait_for_stop().map_err(Error::from)
    }

    fn binding(&self) -> Result<&str, Error> {
        self.info
            .binding
            .as_deref()
            .ok_or_else(|| Error::new("agent_not_ready", "Session has no live chat binding"))
    }

    fn action(&self, method: Method) -> Result<ResponseResult, Error> {
        if let SessionId::Managed(id) = &self.info.id {
            // Serialize admission with CLI stop and require the original daemon's
            // lifetime lease before writing to its socket.
            let session = runtime::Session::open(id)?;
            if session.is_stopped() || !session.running()? {
                return Err(Error::new(
                    "stopped",
                    "The managed agent session has stopped",
                ));
            }
            return request(&session.client(), method);
        }
        request(&self.client, method)
    }

    fn acknowledge(&self, method: Method) -> Result<(), Error> {
        match self.action(method)? {
            ResponseResult::Ok {} => Ok(()),
            _ => Err(unexpected()),
        }
    }

    fn control(&self, method: Method) -> Result<ControlState, Error> {
        match self.action(method)? {
            ResponseResult::AgentControl { control } => Ok(control),
            _ => Err(unexpected()),
        }
    }
}

struct LiveChat {
    chat: Option<Chat>,
    session_id: Option<String>,
    status: AgentStatus,
    revision: u64,
}

fn indexed_native_id(info: &SessionInfo) -> Result<Option<String>, Error> {
    let Some(binding) = &info.binding else {
        return Ok(None);
    };
    match crate::agent_history::for_binding(binding) {
        Ok(history) if history.provider == info.provider.key() => Ok(Some(history.session_id)),
        Ok(_) | Err(crate::agent_history::HistoryError::NotFound) => Ok(None),
        Err(err) => Err(history_error(err)),
    }
}

fn cached_native_id(session: &runtime::Session) -> Option<String> {
    session
        .cached_status()?
        .get("agent_session_id")?
        .as_str()
        .map(str::to_owned)
}

fn live_chat(client: &ApiClient, pane_id: &str) -> Result<LiveChat, Error> {
    match request(
        client,
        Method::ChatSnapshot(PaneTarget {
            pane_id: pane_id.into(),
        }),
    )? {
        ResponseResult::ChatSnapshot {
            chat,
            session_id,
            agent_status,
            revision,
        } => Ok(LiveChat {
            chat,
            session_id,
            status: agent_status,
            revision,
        }),
        _ => Err(unexpected()),
    }
}

fn request(client: &ApiClient, method: Method) -> Result<ResponseResult, Error> {
    Ok(client
        .request(Request {
            id: "agent-sdk".into(),
            method,
        })?
        .result)
}

fn unexpected() -> Error {
    Error::new("invalid_response", "Unexpected response from Atum daemon")
}

fn stale_binding() -> Error {
    Error::new(
        "stale_binding",
        "The pane conversation changed. Discover the session again",
    )
}

impl From<ApiClientError> for Error {
    fn from(err: ApiClientError) -> Self {
        match err {
            ApiClientError::ErrorResponse(response) => Self {
                code: response.error.code,
                message: response.error.message,
            },
            ApiClientError::Io(err) if crate::cli::server_not_running_error(&err) => {
                Self::new("server_not_running", err.to_string())
            }
            ApiClientError::Io(err) => err.into(),
            err => Self::new("invalid_response", err.to_string()),
        }
    }
}

fn history_error(err: crate::agent_history::HistoryError) -> Error {
    use crate::agent_history::HistoryError::*;
    let code = match &err {
        InvalidInput(_) => "invalid_input",
        NotFound => "history_not_found",
        HistoryUnavailable => "history_unavailable",
        CursorExpired => "cursor_expired",
        Io(_) => "history_io",
    };
    Error::new(code, err.to_string())
}

fn read_history(
    client: &ApiClient,
    local_archive: bool,
    provider: Provider,
    id: &str,
    before: Option<&str>,
    limit: usize,
) -> Result<HistoryPage, Error> {
    let params = ChatHistoryReadParams {
        provider: provider.key().into(),
        session_id: id.into(),
        before: before.map(str::to_owned),
        limit,
    };
    match request(client, Method::ChatHistoryRead(params)) {
        Ok(ResponseResult::ChatHistoryPage { page }) => Ok(page),
        Ok(_) => Err(unexpected()),
        Err(err) if local_archive && err.code == "server_not_running" => {
            crate::agent_history::read(provider.key(), id, before, limit).map_err(history_error)
        }
        Err(err) => Err(err),
    }
}

#[cfg(all(test, unix))]
#[path = "client_tests.rs"]
mod tests;
