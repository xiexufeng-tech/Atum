//! Local, persistent coding-agent sessions controlled by short-lived CLI calls.
use std::io;
use std::path::{Path, PathBuf};

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Value};

mod ops;
mod runtime;

#[derive(Debug)]
pub(super) struct Error {
    pub code: String,
    pub message: String,
}

impl Error {
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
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
    matches!(name, "run" | "send" | "status" | "stop")
}

pub(super) fn commands() -> [Command; 4] {
    let id = || Arg::new("id").value_name("SESSION_ID").required(true);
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
            .arg(
                Arg::new("model")
                    .long("model")
                    .value_name("MODEL")
                    .help("Use this model for the session"),
            )
            .arg(
                Arg::new("text")
                    .value_name("PROMPT")
                    .help("Submit a first message once the agent is ready"),
            ),
        Command::new("send")
            .about("Submit a message to an idle background session")
            .arg(id())
            .arg(Arg::new("text").value_name("TEXT").required(true)),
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

fn working_directory(input: &str) -> Result<PathBuf, Error> {
    let path = Path::new(input)
        .canonicalize()
        .map_err(|err| Error::new("invalid_cwd", format!("{input}: {err}")))?;
    if !path.is_dir() {
        return Err(Error::new(
            "invalid_cwd",
            format!("Not a directory: {input}"),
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
    if name == "send" {
        let text = arg("text").expect("required message");
        validate_text(text)?;
        if session.is_stopped() || !session.running()? {
            return Err(Error::new("stopped", "This agent session has stopped"));
        }
        ops::send(&mut session, text)?;
        return Ok(json!({"ok": true, "session_id": id}));
    }
    if name == "stop" {
        if !session.is_stopped() && session.running()? {
            if let Ok(current) = ops::status(&session) {
                session.cache_status(current)?;
            }
        }
        session.stop()?;
        return Ok(json!({"ok": true, "session_id": id, "state": "stopped"}));
    }
    status(&mut session)
}

fn run(args: &ArgMatches) -> Result<Value, Error> {
    let arg = |key| args.get_one::<String>(key).map(String::as_str);
    let agent = arg("agent").expect("required agent");
    let cwd = working_directory(arg("cwd").expect("default cwd"))?;
    let prompt = arg("text");
    if let Some(text) = prompt {
        validate_text(text)?;
    }
    let model = arg("model");
    if model.is_some_and(|value| value.trim().is_empty() || value.chars().any(char::is_control)) {
        return Err(Error::new(
            "invalid_model",
            "Model must contain a name without control characters",
        ));
    }
    let mut session = runtime::Session::create(agent, &cwd)?;
    let started = ops::start(&mut session, agent, &cwd, model).and_then(|()| {
        if let Some(text) = prompt {
            ops::send(&mut session, text)?;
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
    let mut reply = json!({"ok": true, "session_id": session.id()});
    if let Ok(snapshot) = ops::status(&session) {
        if let Some(native) = snapshot["agent_session_id"].as_str() {
            reply["agent_session_id"] = json!(native);
        }
    }
    session.publish()?;
    Ok(reply)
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
