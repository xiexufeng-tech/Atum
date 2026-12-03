//! Run on a worker thread when embedding this blocking API in a UI.
use atum::agent::{AgentClient, ChatRole, Provider, RunOptions, SessionState, SubscriptionEvent};
use std::{env, error::Error, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let executable = args
        .next()
        .ok_or("expected the path to the Atum executable")?;
    let client = AgentClient::new(executable);
    let Some(directory) = args.next() else {
        for session in client.list_sessions()? {
            println!("{:?} {:?}", session.info().id, session.info().provider);
        }
        return Ok(());
    };

    let prompt = args
        .next()
        .and_then(|value| value.into_string().ok())
        .ok_or("expected a UTF-8 prompt after the working directory")?;
    let run = client.run(RunOptions::new(Provider::Codex, directory))?;
    let session = run.session;
    println!("Session {:?}", session.info().id);
    let mut subscription = session.subscribe()?;
    session.send(prompt, args.map(PathBuf::from).collect())?;
    loop {
        match subscription.next_event()? {
            SubscriptionEvent::Initial(view)
            | SubscriptionEvent::Updated(view)
            | SubscriptionEvent::Resynced(view) => {
                println!("Revision {}: {:?}", view.revision, view.state);
                if let Some(chat) = view.chat {
                    if let Some(message) = chat.messages.last() {
                        println!("{:?}: {}", message.role, message.text);
                        if message.role == ChatRole::Assistant
                            && !chat.thinking
                            && matches!(view.state, SessionState::Idle | SessionState::Done)
                        {
                            return Ok(());
                        }
                    }
                    if chat.question.is_some() || chat.control.and_then(|c| c.approval).is_some() {
                        println!("Waiting for a response in the agent session.");
                        return Ok(());
                    }
                }
                if matches!(
                    view.state,
                    atum::agent::SessionState::Done | atum::agent::SessionState::Stopped
                ) {
                    return Ok(());
                }
            }
            SubscriptionEvent::Gap { .. } => continue,
        }
    }
}
