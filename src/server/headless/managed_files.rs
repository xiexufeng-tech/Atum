use super::*;
use crate::api::schema::{AgentPromptFilesParams, ChatSendParams, ResponseResult, SuccessResponse};
use crate::codex_transcript::ChatProvider;
use std::sync::mpsc::Sender;

#[derive(Debug)]
pub(crate) struct FilePrompt {
    id: String,
    target: String,
    binding: String,
    text: String,
    initial_input: Option<Instant>,
    first_poll: bool,
    failed: Option<Arc<AtomicBool>>,
    respond_to: Sender<String>,
}

pub(super) fn chat_response(id: String, result: Result<(), (&str, String)>) -> String {
    match result {
        Ok(()) => serde_json::to_string(&SuccessResponse {
            id,
            result: ResponseResult::Ok {},
        })
        .expect("serialize chat submission"),
        Err((code, message)) => crate::server::client_commands::error_response(id, code, message),
    }
}

impl HeadlessServer {
    pub(super) fn start_chat_send(
        &mut self,
        id: String,
        params: ChatSendParams,
        respond_to: Sender<String>,
    ) {
        let runtime = match self.bound_chat_runtime(&params.pane_id, &params.binding) {
            Ok(runtime) => runtime,
            Err((code, message)) => {
                let _ = respond_to.send(chat_response(id, Err((code, message.into()))));
                return;
            }
        };
        if let Err(error) = self.check_chat_composer(
            &params.pane_id,
            &params.binding,
            &params.text,
            !params.paths.is_empty(),
            runtime,
            true,
        ) {
            let _ = respond_to.send(chat_response(id, Err(error)));
            return;
        }
        if params.paths.is_empty() {
            let bytes = app::codex_chat_submission(runtime, &params.text);
            let result = self.send_chat_input(runtime, &params.binding, bytes.into());
            let _ = respond_to.send(chat_response(
                id,
                result.map_err(|error| ("input_unavailable", error)),
            ));
            return;
        }
        if params.paths.len() > protocol::MAX_CHAT_ATTACHMENTS
            || params.paths.iter().any(|path| !path.is_absolute())
        {
            let _ = respond_to.send(chat_response(
                id,
                Err((
                    "invalid_attachment",
                    "expected up to four absolute local file paths".into(),
                )),
            ));
            return;
        }
        let job = FilePrompt {
            id,
            target: params.pane_id,
            binding: params.binding,
            text: params.text,
            initial_input: runtime.chat_input_time(),
            first_poll: true,
            failed: None,
            respond_to,
        };
        self.prepare_file_prompt(job, params.paths);
    }

    pub(super) fn start_managed_file_prompt(
        &mut self,
        id: String,
        params: AgentPromptFilesParams,
        respond_to: Sender<String>,
    ) {
        if !self.managed_session
            || params.paths.is_empty()
            || params.paths.len() > protocol::MAX_CHAT_ATTACHMENTS
            || params.paths.iter().any(|p| !p.is_absolute())
            || params.text.len() > protocol::MAX_CHAT_INPUT
            || params
                .text
                .chars()
                .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
            || self.app.parse_pane_id(&params.target).is_none()
        {
            let _ = respond_to.send(crate::server::client_commands::error_response(
                id,
                "invalid_attachment",
                "Expected local files and a valid prompt in a managed session",
            ));
            return;
        }
        let (binding, failed) = match self.app.reserve_attachment_turn(id.clone(), &params.target) {
            Ok(state) => state,
            Err(response) => {
                let _ = respond_to.send(response);
                return;
            }
        };
        let initial_input = self
            .bound_chat_runtime(&params.target, &binding)
            .ok()
            .and_then(|runtime| runtime.chat_input_time());
        let job = FilePrompt {
            id,
            target: params.target,
            text: params.text,
            initial_input,
            first_poll: true,
            binding,
            failed: Some(failed),
            respond_to,
        };
        self.prepare_file_prompt(job, params.paths);
    }

    fn prepare_file_prompt(&mut self, job: FilePrompt, paths: Vec<PathBuf>) {
        if !self.chat_file_bindings.insert(job.binding.clone()) {
            if let Some(failed) = &job.failed {
                failed.store(true, Ordering::Release);
            }
            let _ = job.respond_to.send(chat_response(
                job.id,
                Err((
                    "agent_busy",
                    "another file submission is in progress".into(),
                )),
            ));
            return;
        }
        let job = Box::new(job);
        let tx = self.server_event_tx.clone();
        tokio::task::spawn_blocking(move || {
            let provider = ChatProvider::from_binding(&job.binding);
            let pending = crate::client::chat_images::uploads_from_paths(&paths)
                .and_then(|uploads| PendingChatImages::stage(0, provider, &job.text, &uploads));
            let _ = tx.blocking_send(ServerEvent::ManagedFilePrompt { job, pending });
        });
    }

    pub(super) fn advance_managed_file_prompt(
        &mut self,
        mut job: FilePrompt,
        pending: Result<PendingChatImages, String>,
    ) {
        let mut pending = pending;
        let step: Result<bool, (&str, String)> = (|| {
            let task = pending
                .as_mut()
                .map_err(|error| ("attachment_failed", error.clone()))?;
            let runtime = self
                .bound_chat_runtime(&job.target, &job.binding)
                .map_err(|(code, message)| (code, message.to_owned()))?;
            self.check_chat_interaction(&job.target, runtime, true)?;
            let provider = ChatProvider::from_binding(&job.binding);
            if job.first_poll {
                job.first_poll = false;
                if job.initial_input != runtime.chat_input_time()
                    || !runtime.chat_composer_empty(provider)
                {
                    return Err((
                        "composer_unavailable",
                        "Native input changed while the files were being prepared".into(),
                    ));
                }
            }
            if let Some(bytes) = task
                .advance(runtime, provider, &job.text)
                .map_err(|error| ("attachment_failed", error))?
            {
                self.send_chat_input(runtime, &job.binding, bytes)
                    .map_err(|error| ("input_unavailable", error))?;
                task.submitted();
                Ok(true)
            } else {
                Ok(false)
            }
        })();
        let result = match step {
            Ok(false) => {
                let tx = self.server_event_tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let _ = tx
                        .send(ServerEvent::ManagedFilePrompt {
                            job: Box::new(job),
                            pending,
                        })
                        .await;
                });
                return;
            }
            Ok(true) => Ok(()),
            Err((code, error)) => {
                let code = if let Some(failed) = &job.failed {
                    failed.store(true, Ordering::Release);
                    "attachment_failed"
                } else {
                    code
                };
                Err((code, error))
            }
        };
        let response = chat_response(job.id, result);
        self.chat_file_bindings.remove(&job.binding);
        let _ = job.respond_to.send(response);
    }
}
