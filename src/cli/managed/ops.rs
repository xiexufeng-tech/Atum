use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::runtime::Session;
use super::Error;
use crate::api::client::ApiClientError;
use crate::api::schema::{
    AgentCompletedReply, AgentInfo, AgentPromptParams, AgentStartParams, AgentStatus, AgentTarget,
    ErrorBody, Method, PaneReadParams, ReadFormat, ReadIntent, ReadSource, Request, ResponseResult,
    WorkspaceCreateParams,
};

const START_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(150);

pub(super) fn start(session: &mut Session, agent: &str, cwd: &Path) -> Result<(), Error> {
    if !matches!(agent, "codex" | "claude" | "agy") {
        return Err(Error::new(
            "unsupported_agent",
            format!("unsupported agent {agent}"),
        ));
    }
    let cwd = cwd
        .to_str()
        .ok_or_else(|| Error::new("invalid_cwd", "working directory must be valid UTF-8"))?;
    let result = call(
        session,
        Method::WorkspaceCreate(WorkspaceCreateParams {
            source_workspace_id: None,
            cwd: Some(cwd.to_owned()),
            focus: true,
            label: None,
            env: Default::default(),
        }),
    )
    .map_err(api_error)?;
    let ResponseResult::WorkspaceCreated { root_pane, .. } = result else {
        return Err(unexpected_result());
    };
    let pane = &root_pane.pane_id;
    let params = AgentStartParams {
        name: "managed".into(),
        kind: agent.into(),
        pane_id: pane.clone(),
        args: Vec::new(),
        timeout_ms: Some(START_TIMEOUT.as_millis() as u64),
    };
    // Only this command can own this newly created pane. Its login shell
    // may still be running initialization commands when the PTY first opens.
    let shell_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match call(session, Method::AgentStart(params.clone())).map_err(api_error) {
            Ok(ResponseResult::AgentStarted { .. }) => break,
            Ok(_) => return Err(unexpected_result()),
            Err(err) if err.code == "agent_pane_busy" && Instant::now() < shell_deadline => {
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(err) => return Err(err),
        }
    }
    let deadline = Instant::now() + START_TIMEOUT;
    let cli_on_path = crate::integration::command_available(agent);
    loop {
        // The pane shell may add its own PATH. Its own failed lookup is
        // definitive, while an absent executable on the caller's PATH isn't.
        if !cli_on_path && shell_reports_missing_agent(session, pane, agent)? {
            return Err(Error::new(
                "not_installed",
                format!("{agent} was not found by the pane shell"),
            ));
        }
        let info = match inspect(session, pane) {
            Ok(info) => info,
            Err(err) if err.code == "agent_not_found" => {
                if Instant::now() >= deadline {
                    return Err(start_timeout(agent));
                }
                return Err(Error::new(
                    "agent_start_failed",
                    format!("{agent} exited before its input prompt became ready"),
                ));
            }
            Err(err) => return Err(err),
        };
        if info.agent.agent_status == AgentStatus::Blocked || info.blocked_reason.is_some() {
            return Err(info.blocked_error());
        }
        if info.agent.terminal_id != root_pane.terminal_id
            || info.agent.name.as_deref() != Some("managed")
        {
            return Err(Error::new(
                "agent_start_failed",
                format!("{agent} exited before becoming ready"),
            ));
        }
        if info.agent.interactive_ready
            && info.composer_ready
            && !info.busy
            && info.agent.agent.as_deref() == Some(agent)
        {
            return session.activate(pane);
        }
        if Instant::now() >= deadline {
            return Err(start_timeout(agent));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn start_timeout(agent: &str) -> Error {
    Error::new(
        "timeout",
        format!("timed out waiting for the {agent} input prompt"),
    )
}

fn shell_reports_missing_agent(session: &Session, pane: &str, agent: &str) -> Result<bool, Error> {
    let result = call(
        session,
        Method::PaneRead(PaneReadParams {
            pane_id: pane.to_owned(),
            source: ReadSource::Visible,
            lines: Some(12),
            format: ReadFormat::Text,
            strip_ansi: true,
            intent: ReadIntent::Passive,
        }),
    )
    .map_err(api_error)?;
    let ResponseResult::PaneRead { read } = result else {
        return Err(unexpected_result());
    };
    let messages = [
        format!("command not found: {agent}"),
        format!("unknown command: {agent}"),
        format!("{agent}: command not found"),
        format!("{agent}: not found"),
        format!("'{agent}' is not recognized"),
        format!("the term '{agent}' is not recognized"),
    ];
    Ok(read
        .text
        .to_ascii_lowercase()
        .lines()
        .any(|line| messages.iter().any(|message| line.contains(message))))
}

pub(super) fn send(session: &mut Session, text: &str) -> Result<(), Error> {
    let pane = pane_id(session)?;
    // The daemon checks readiness and reserves the turn in the same event loop.
    let response = call(
        session,
        Method::AgentPromptIdle(AgentPromptParams {
            target: pane.to_owned(),
            text: text.to_owned(),
            wait: None,
        }),
    );
    match response {
        Ok(ResponseResult::AgentPrompted { .. }) => Ok(()),
        Ok(_) => Err(unexpected_result()),
        Err(ApiClientError::ErrorResponse(response)) if response.error.code == "agent_blocked" => {
            match inspect(session, pane) {
                Ok(info) if info.blocked_reason.is_some() => Err(info.blocked_error()),
                _ => Err(server_error(response.error)),
            }
        }
        Err(ApiClientError::ErrorResponse(response))
            if response.error.code == "agent_not_found" =>
        {
            Err(Error::new("stopped", "agent process has exited"))
        }
        Err(ApiClientError::ErrorResponse(response))
            if response.error.code == "agent_not_ready" =>
        {
            if status(session).is_ok_and(|snapshot| snapshot["state"] == "stopped") {
                return Err(Error::new("stopped", "agent process has exited"));
            }
            Err(server_error(response.error))
        }
        Err(error) => Err(api_error(error)),
    }
}

pub(super) fn status(session: &Session) -> Result<Value, Error> {
    let info = match inspect(session, pane_id(session)?) {
        Ok(info) => info,
        Err(error) if error.code == "agent_not_found" => return Ok(stopped_status(session)),
        Err(error) => return Err(error),
    };
    let state = info.state();
    let mut result = json!({
        "state": state,
        "last_reply": info.last_reply.map(|reply| reply.text),
    });
    if let Some(controls) = match state {
        "stopped" => None,
        _ => match control_status(session) {
            Ok(controls) => Some(controls),
            // A published session can outlive the binary that started its daemon.
            Err(error)
                if matches!(
                    error.code.as_str(),
                    "invalid_request" | "unknown_method" | "agent_not_found"
                ) =>
            {
                None
            }
            Err(error) => return Err(error),
        },
    } {
        result["model"] = json!(controls.model);
        result["permission_mode"] = json!(controls.permission);
        result["approval"] = json!(controls.approval);
        if controls.approval.is_some() {
            result["state"] = json!("blocked");
            result["blocked_reason"] = json!("approval_required");
        }
    }
    if let Some(id) = info.cli_session_id {
        result["agent_session_id"] = Value::String(id);
    }
    if let Some(reason) = info.blocked_reason {
        result["blocked_reason"] = Value::String(reason);
    }
    Ok(result)
}

pub(super) fn stopped_status(session: &Session) -> Value {
    let mut result = session
        .cached_status()
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({"last_reply": null}));
    result["state"] = json!("stopped");
    if let Some(object) = result.as_object_mut() {
        object.remove("blocked_reason");
        object.insert("approval".into(), Value::Null);
    }
    result
}

struct Inspection {
    agent: AgentInfo,
    cli_session_id: Option<String>,
    last_reply: Option<AgentCompletedReply>,
    blocked_reason: Option<String>,
    busy: bool,
    composer_ready: bool,
}

impl Inspection {
    fn state(&self) -> &'static str {
        if self.agent.agent_status == AgentStatus::Blocked || self.blocked_reason.is_some() {
            return "blocked";
        }
        if self.busy || self.agent.agent_status == AgentStatus::Working {
            return "working";
        }
        if !self.agent.interactive_ready {
            return "stopped";
        }
        if self.agent.agent_status == AgentStatus::Done
            || self.agent.completion_seq.is_some()
            || self.last_reply.is_some()
        {
            return "done";
        }
        "idle"
    }

    fn blocked_error(&self) -> Error {
        Error::new(
            "blocked",
            self.blocked_reason
                .as_deref()
                .unwrap_or("agent requires interactive input"),
        )
    }
}

fn pane_id(session: &Session) -> Result<&str, Error> {
    session
        .pane_id()
        .ok_or_else(|| Error::new("agent_not_ready", "session has no agent pane"))
}

fn inspect(session: &Session, pane: &str) -> Result<Inspection, Error> {
    match call(
        session,
        Method::AgentInspect(AgentTarget {
            target: pane.to_owned(),
        }),
    )
    .map_err(api_error)?
    {
        ResponseResult::AgentInspection {
            agent,
            cli_session_id,
            last_reply,
            blocked_reason,
            busy,
            composer_ready,
        } => Ok(Inspection {
            agent,
            cli_session_id,
            last_reply,
            blocked_reason,
            busy,
            composer_ready,
        }),
        _ => Err(unexpected_result()),
    }
}

fn call(session: &Session, method: Method) -> Result<ResponseResult, ApiClientError> {
    session
        .client()
        .request(Request {
            id: "managed".into(),
            method,
        })
        .map(|response| response.result)
}

fn unexpected_result() -> Error {
    Error::new(
        "invalid_response",
        "unexpected response from managed Atum server",
    )
}

fn api_error(error: ApiClientError) -> Error {
    match error {
        ApiClientError::ErrorResponse(response) => server_error(response.error),
        error => Error::new("server_error", error.to_string()),
    }
}

fn server_error(error: ErrorBody) -> Error {
    let code = match error.code.as_str() {
        "agent_blocked" => "blocked",
        "agent_busy" => "busy",
        code => code,
    };
    Error::new(code, error.message)
}

pub(super) fn send_message(
    session: &mut Session,
    text: &str,
    paths: Vec<std::path::PathBuf>,
) -> Result<(), Error> {
    if paths.is_empty() {
        return send(session, text);
    }
    let params = crate::api::schema::AgentPromptFilesParams {
        target: pane_id(session)?.to_owned(),
        text: text.to_owned(),
        paths,
    };
    match call(session, Method::AgentPromptFiles(params)).map_err(api_error)? {
        ResponseResult::Ok {} => Ok(()),
        _ => Err(unexpected_result()),
    }
}

fn control(
    session: &Session,
    method: Method,
) -> Result<crate::api::schema::AgentControlState, Error> {
    match call(session, method).map_err(api_error)? {
        ResponseResult::AgentControl { control } => Ok(control),
        _ => Err(unexpected_result()),
    }
}

fn control_status(session: &Session) -> Result<crate::api::schema::AgentControlState, Error> {
    control(
        session,
        Method::AgentControlStatus(crate::api::schema::AgentControlTarget {
            target: pane_id(session)?.into(),
            binding: None,
        }),
    )
}

fn menu(
    session: &Session,
    kind: crate::api::schema::AgentControlKind,
) -> Result<crate::api::schema::AgentControlMenu, Error> {
    let state = control(
        session,
        Method::AgentControlOptions(crate::api::schema::AgentControlOptionsParams {
            target: pane_id(session)?.into(),
            binding: None,
            kind,
        }),
    )?;
    state
        .menu
        .ok_or_else(|| Error::new("unavailable", "The agent did not return any choices"))
}

pub(super) fn options(session: &Session) -> Result<Value, Error> {
    use crate::api::schema::AgentControlKind;
    let models = menu(session, AgentControlKind::Model)?;
    let permissions = menu(session, AgentControlKind::Permission)?;
    let state = control_status(session)?;
    Ok(
        json!({"provider": state.provider, "model": state.model, "permission_mode": state.permission,
        "models": models, "permission_modes": permissions}),
    )
}

pub(super) fn set(
    session: &Session,
    model: Option<&str>,
    permission: Option<&str>,
) -> Result<Value, Error> {
    use crate::api::schema::{AgentControlKind, AgentControlSetParams};
    let (kind, value) = match (model, permission) {
        (Some(v), None) => (AgentControlKind::Model, v),
        (None, Some(v)) => (AgentControlKind::Permission, v),
        _ => {
            return Err(Error::new(
                "invalid_arguments",
                "Select exactly one setting",
            ))
        }
    };
    let options = menu(session, kind)?;
    let option = options
        .options
        .iter()
        .find(|o| o.value.eq_ignore_ascii_case(value) || o.label.eq_ignore_ascii_case(value))
        .ok_or_else(|| {
            Error::new(
                "invalid_choice",
                format!("Unknown choice {value}. Use atum agent options to list available values."),
            )
        })?;
    let state = control(
        session,
        Method::AgentControlSet(AgentControlSetParams {
            target: pane_id(session)?.into(),
            binding: None,
            kind,
            value: option.value.clone(),
            token: options.token,
        }),
    )?;
    Ok(
        json!({"model": state.model, "permission_mode": state.permission, "approval": state.approval}),
    )
}

pub(super) fn approve(session: &Session, request: &str, choice: &str) -> Result<Value, Error> {
    use crate::api::schema::AgentControlApproveParams;
    let state = control(
        session,
        Method::AgentControlApprove(AgentControlApproveParams {
            target: pane_id(session)?.into(),
            binding: None,
            value: choice.into(),
            token: request.into(),
        }),
    )?;
    Ok(json!({"approval": state.approval}))
}
