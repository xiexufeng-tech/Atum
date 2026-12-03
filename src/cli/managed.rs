//! Local, persistent coding-agent sessions controlled by short-lived CLI calls.
use std::io;
use std::path::{Path, PathBuf};

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Value};

use crate::api::schema::AgentControlKind;

mod ops;
pub(crate) mod runtime;

#[derive(Debug)]
pub(crate) struct Error {
    pub code: String,
    pub message: String,
}

impl Error {
    pub(crate) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::new("io_error", error.to_string())
    }
}

pub(crate) fn is_command(name: &str) -> bool {
    matches!(
        name,
        "run" | "send" | "status" | "stop" | "options" | "set" | "approve"
    )
}

pub(super) fn commands() -> [Command; 7] {
    let id = || Arg::new("id").value_name("SESSION_ID").required(true);
    let model = || Arg::new("model").long("model").value_name("MODEL");
    let effort = || Arg::new("effort").long("effort").value_name("LEVEL");
    let permission = || {
        Arg::new("permission-mode")
            .long("permission-mode")
            .value_name("MODE")
    };
    let files = || {
        Arg::new("file")
            .long("file")
            .value_name("PATH")
            .action(clap::ArgAction::Append)
            .value_hint(clap::ValueHint::FilePath)
            .help("Attach a copy of this local file (repeatable)")
    };
    [
        Command::new("run")
            .about("Start a background coding session and return its ID as JSON")
            .arg(
                Arg::new("agent")
                    .long("agent")
                    .required(true)
                    .value_parser(["codex", "claude", "agy"]),
            )
            .arg(
                Arg::new("cwd")
                    .long("cwd")
                    .value_name("DIR")
                    .default_value(".")
                    .value_hint(clap::ValueHint::DirPath),
            )
            .arg(model())
            .arg(effort())
            .arg(permission())
            .arg(files())
            .arg(
                Arg::new("text")
                    .value_name("PROMPT")
                    .help("Submit a first message once the agent is ready"),
            ),
        Command::new("send")
            .about("Submit a message to an idle background session")
            .arg(id())
            .arg(files())
            .arg(
                Arg::new("text")
                    .value_name("TEXT")
                    .required_unless_present("file"),
            ),
        Command::new("options")
            .about("List native models, reasoning effort levels and permission modes")
            .arg(id()),
        Command::new("set")
            .about("Change one setting in a running session")
            .arg(id())
            .arg(model())
            .arg(effort())
            .arg(permission())
            .group(
                clap::ArgGroup::new("setting")
                    .args(["model", "effort", "permission-mode"])
                    .required(true),
            ),
        Command::new("approve")
            .about("Answer the current native approval request")
            .arg(id())
            .arg(
                Arg::new("request")
                    .long("request")
                    .value_name("REQUEST_ID")
                    .required(true),
            )
            .arg(
                Arg::new("choice")
                    .long("choice")
                    .value_name("CHOICE_ID")
                    .required(true),
            ),
        Command::new("status")
            .about("Get the session state and most recent complete reply as JSON")
            .arg(id()),
        Command::new("stop")
            .about("Stop one background session")
            .arg(id()),
    ]
}

pub(super) fn dispatch(args: &[String]) -> io::Result<i32> {
    let name = args[0].as_str();
    let command = commands()
        .into_iter()
        .find(|cmd| cmd.get_name() == name)
        .expect("managed subcommand");
    let matches = match command
        .bin_name(format!("atum agent {name}"))
        .no_binary_name(true)
        .try_get_matches_from(&args[1..])
    {
        Ok(matches) => matches,
        Err(err) if err.kind() == clap::error::ErrorKind::DisplayHelp => {
            return super::print_clap_error(&err)
        }
        Err(err) => return output_error(Error::new("invalid_arguments", err.to_string()), 2),
    };
    match execute(name, &matches) {
        Ok(reply) => {
            println!("{reply}");
            Ok(0)
        }
        Err(error) => output_error(error, 1),
    }
}

fn output_error(error: Error, exit: i32) -> io::Result<i32> {
    println!(
        "{}",
        json!({"ok": false, "error": {"code": error.code, "message": error.message}})
    );
    Ok(exit)
}

fn working_directory(input: &Path) -> Result<PathBuf, Error> {
    let path = input
        .canonicalize()
        .map_err(|err| Error::new("invalid_cwd", format!("{}: {err}", input.display())))?;
    if !path.is_dir() {
        return Err(Error::new(
            "invalid_cwd",
            format!("Not a directory: {}", input.display()),
        ));
    }
    Ok(path)
}

fn execute(name: &str, args: &ArgMatches) -> Result<Value, Error> {
    if name == "run" {
        return run(args);
    }
    let arg = |key| args.get_one::<String>(key).map(String::as_str);
    let id = arg("id").expect("required session ID");
    let mut session = runtime::Session::open(id)?;
    if !matches!(name, "status" | "stop") && (session.is_stopped() || !session.running()?) {
        return Err(Error::new("stopped", "This agent session has stopped"));
    }
    if name == "stop" {
        stop(&mut session)?;
        return Ok(json!({"ok": true, "session_id": id, "state": "stopped"}));
    }
    let mut reply = match name {
        "options" => ops::options(&session)?,
        "set" => {
            let (kind, value) = [
                (AgentControlKind::Model, arg("model")),
                (AgentControlKind::Effort, arg("effort")),
                (AgentControlKind::Permission, arg("permission-mode")),
            ]
            .into_iter()
            .find_map(|(kind, value)| Some((kind, value?)))
            .expect("one setting required");
            let state = ops::set(&session, kind, value, std::time::Duration::ZERO)?;
            json!({
                "model":state.model, "effort":state.effort, "permission_mode":state.permission,
                "approval":state.approval,
            })
        }
        "approve" => ops::approve(&session, arg("request").unwrap(), arg("choice").unwrap())?,
        "send" => {
            let paths = validate_attachments(attachment_paths(args))?;
            let text = arg("text").unwrap_or_default();
            if paths.is_empty() {
                validate_text(text)?;
            }
            ops::send_message(&mut session, text, paths)?;
            json!({})
        }
        "status" => return status(&mut session),
        _ => unreachable!(),
    };
    reply["ok"] = json!(true);
    reply["session_id"] = json!(id);
    Ok(reply)
}

pub(crate) fn stop(session: &mut runtime::Session) -> Result<(), Error> {
    if !session.is_stopped() && session.running()? {
        cache_before_stop(session)?;
    }
    session.stop()
}

pub(crate) fn cache_before_stop(session: &mut runtime::Session) -> Result<(), Error> {
    if let Ok(current) = ops::status(session) {
        session.cache_status(current)?;
    }
    if let Some(pane) = session.pane_id() {
        // Older daemons still support stop and the original cached CLI status.
        let request = crate::api::schema::Request {
            id: "managed:stop".into(),
            method: crate::api::schema::Method::ChatSnapshot(crate::api::schema::PaneTarget {
                pane_id: pane.into(),
            }),
        };
        if let Ok(crate::api::schema::SuccessResponse {
            result:
                crate::api::schema::ResponseResult::ChatSnapshot {
                    chat: Some(chat),
                    session_id,
                    ..
                },
            ..
        }) = session.client().request(request)
        {
            session.cache_binding(&chat.binding, session_id.as_deref())?;
        }
    }
    Ok(())
}

fn attachment_paths(args: &ArgMatches) -> Vec<PathBuf> {
    args.get_many::<String>("file")
        .into_iter()
        .flatten()
        .map(PathBuf::from)
        .collect()
}

pub(crate) fn validate_attachments(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>, Error> {
    let paths = paths
        .into_iter()
        .map(std::path::absolute)
        .collect::<Result<Vec<_>, _>>()?;
    if paths.len() > crate::protocol::MAX_CHAT_ATTACHMENTS {
        return Err(Error::new(
            "invalid_attachment",
            "A message accepts at most four attachments",
        ));
    }
    let mut total = 0_u64;
    for path in &paths {
        let metadata = path.metadata().map_err(|err| {
            Error::new("invalid_attachment", format!("{}: {err}", path.display()))
        })?;
        total = total.saturating_add(metadata.len());
        if !metadata.is_file() || total > crate::protocol::MAX_CLIPBOARD_IMAGE_PAYLOAD as u64 {
            return Err(Error::new(
                "invalid_attachment",
                "Attachments must be regular files totaling at most 16 MiB",
            ));
        }
    }
    Ok(paths)
}

fn run(args: &ArgMatches) -> Result<Value, Error> {
    let arg = |key| args.get_one::<String>(key).map(String::as_str);
    let options = crate::agent::RunOptions {
        provider: crate::agent::Provider::from_command(arg("agent").expect("required agent"))
            .expect("supported agent"),
        cwd: PathBuf::from(arg("cwd").expect("default cwd")),
        prompt: arg("text").map(str::to_owned),
        attachments: attachment_paths(args),
        model: arg("model").map(str::to_owned),
        effort: arg("effort").map(str::to_owned),
        permission_mode: arg("permission-mode").map(str::to_owned),
    };
    let (mut session, startup) = launch(options, &std::env::current_exe()?)?;
    let mut reply = json!({"ok":true, "session_id": session.id()});
    if let Some(native) = startup.native_session_id {
        reply["agent_session_id"] = json!(native);
    }
    if let Some(approval) = startup.approval {
        reply["state"] = json!("blocked");
        reply["approval"] = json!(approval);
        reply["prompt_submitted"] = json!(false);
    }
    session.publish()?;
    Ok(reply)
}

#[derive(Default)]
pub(crate) struct Startup {
    pub(crate) native_session_id: Option<String>,
    pub(crate) approval: Option<crate::api::schema::AgentControlMenu>,
}

pub(crate) fn launch(
    options: crate::agent::RunOptions,
    executable: &Path,
) -> Result<(runtime::Session, Startup), Error> {
    let agent = options.provider.command();
    let cwd = working_directory(&options.cwd)?;
    let prompt = options.prompt.as_deref();
    let paths = validate_attachments(options.attachments)?;
    if let Some(text) = prompt.filter(|_| paths.is_empty()) {
        validate_text(text)?;
    }
    let model = options.model.as_deref();
    let effort = options.effort.as_deref();
    if model.is_some_and(|value| value.trim().is_empty() || value.chars().any(char::is_control)) {
        return Err(Error::new(
            "invalid_model",
            "Model must contain a name without control characters",
        ));
    }
    if effort.is_some_and(|value| value.trim().is_empty() || value.chars().any(char::is_control)) {
        return Err(Error::new(
            "invalid_effort",
            "Effort must be a nonempty level without control characters",
        ));
    }
    if options
        .permission_mode
        .as_deref()
        .is_some_and(|value| value.trim().is_empty() || value.chars().any(char::is_control))
    {
        return Err(Error::new(
            "invalid_permission_mode",
            "Permission mode must be a nonempty name without control characters",
        ));
    }
    let mut session = runtime::Session::create(agent, &cwd, executable)?;
    let mut startup = Startup::default();
    let native_effort = effort.filter(|_| agent == "agy");
    let native_args = native_effort_args(model, native_effort);
    let started = ops::start(&mut session, agent, &cwd, native_args).and_then(|()| {
        let set = |kind, value| ops::set(&session, kind, value, ops::START_CONTROL_WAIT);
        if let Some(level) = native_effort {
            ops::verify_start_effort(&session, model, level)?;
        } else {
            if let Some(model) = model {
                set(AgentControlKind::Model, model)?;
            }
            if let Some(effort) = effort {
                set(AgentControlKind::Effort, effort)?;
            }
        }
        if let Some(mode) = options.permission_mode.as_deref() {
            startup.approval = set(AgentControlKind::Permission, mode)?.approval;
            if startup.approval.is_some() {
                return Ok(());
            }
        }
        if prompt.is_some() || !paths.is_empty() {
            ops::send_message(&mut session, prompt.unwrap_or_default(), paths)?;
        }
        Ok(())
    });
    if let Err(mut err) = started {
        if let Err(stop_error) = session.stop() {
            err.message.push_str(&format!(
                "; cleanup of {} failed: {}",
                session.id(),
                stop_error.message
            ));
        }
        return Err(err);
    }
    if let Ok(snapshot) = ops::status(&session) {
        startup.native_session_id = snapshot["agent_session_id"].as_str().map(str::to_owned);
        session.cache_status(snapshot)?;
    }
    Ok((session, startup))
}

fn native_effort_args(model: Option<&str>, effort: Option<&str>) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(effort) = effort {
        if let Some(model) = model {
            args.extend(["--model".into(), agy_model_id(model)]);
        }
        args.extend(["--effort".into(), effort.to_ascii_lowercase()]);
    }
    args
}

fn agy_model_id(name: &str) -> String {
    // The native picker shows "Gemini 3.1 Pro". agy --model accepts "gemini-3.1-pro".
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
}

fn status(session: &mut runtime::Session) -> Result<Value, Error> {
    let mut snapshot = if !session.is_stopped() && session.running()? {
        let current = ops::status(session)?;
        if session.cached_status() != Some(&current) {
            session.cache_status(current.clone())?;
        }
        if current["state"] == "stopped" {
            session.stop()?;
        }
        current
    } else {
        ops::stopped_status(session)
    };
    snapshot["ok"] = json!(true);
    snapshot["session_id"] = json!(session.id());
    Ok(snapshot)
}

fn validate_text(text: &str) -> Result<(), Error> {
    if text.trim().is_empty() {
        Err(Error::new("invalid_prompt", "Message must contain text"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_can_accompany_model_at_start_but_set_changes_only_one() {
        let command = |name: &str| {
            commands()
                .into_iter()
                .find(|cmd| cmd.get_name() == name)
                .unwrap()
        };
        let args = command("run")
            .try_get_matches_from([
                "run",
                "--agent",
                "agy",
                "--model",
                "Gemini Pro",
                "--effort",
                "high",
            ])
            .unwrap();
        assert_eq!(args.get_one::<String>("model").unwrap(), "Gemini Pro");
        assert_eq!(args.get_one::<String>("effort").unwrap(), "high");
        assert!(command("set")
            .try_get_matches_from(["set", "id", "--effort", "high"])
            .is_ok());
        for flag in ["--model", "--permission-mode"] {
            assert!(command("set")
                .try_get_matches_from(["set", "id", "--effort", "high", flag, "x"])
                .is_err());
        }
    }

    #[test]
    fn agy_starts_with_both_flags_when_a_model_and_effort_are_requested() {
        assert_eq!(
            native_effort_args(Some("Gemini Pro"), Some("High")),
            ["--model", "gemini-pro", "--effort", "high"]
        );
        assert_eq!(native_effort_args(None, Some("low")), ["--effort", "low"]);
        assert!(native_effort_args(Some("Gemini Pro"), None).is_empty());
    }
}
