use super::*;
use crate::api::schema::{AgentPromptFilesParams, ResponseResult, SuccessResponse};
use crate::codex_transcript::ChatProvider;
use std::sync::mpsc::Sender;

#[derive(Debug)]
pub(crate) struct FilePrompt {
    id: String,
    target: String,
    binding: String,
    text: String,
    first_poll: bool,
    failed: Arc<AtomicBool>,
    respond_to: Sender<String>,
}

impl HeadlessServer {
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
        let job = Box::new(FilePrompt {
            id,
            target: params.target,
            text: params.text,
            first_poll: true,
            binding,
            failed,
            respond_to,
        });
        let tx = self.server_event_tx.clone();
        tokio::task::spawn_blocking(move || {
            let provider = ChatProvider::from_binding(&job.binding);
            let pending = crate::client::chat_images::uploads_from_paths(&params.paths)
                .and_then(|uploads| PendingChatImages::stage(0, provider, &job.text, &uploads));
            let _ = tx.blocking_send(ServerEvent::ManagedFilePrompt { job, pending });
        });
    }

    pub(super) fn advance_managed_file_prompt(
        &self,
        mut job: FilePrompt,
        pending: Result<PendingChatImages, String>,
    ) {
        let mut pending = pending;
        let step: Result<bool, String> = (|| {
            let task = pending.as_mut().map_err(|error| error.clone())?;
            let (ws, pane) = self
                .app
                .parse_pane_id(&job.target)
                .ok_or("Agent pane was closed")?;
            let runtime = self
                .app
                .state
                .runtime_for_pane_in_workspace(&self.app.terminal_runtimes, ws, pane)
                .filter(|runtime| runtime.codex_chat_binding_is_current(&job.binding))
                .ok_or("Agent session changed before the files were submitted")?;
            let provider = ChatProvider::from_binding(&job.binding);
            if job.first_poll && !runtime.chat_composer_empty(provider) {
                return Err("Native input changed while the files were being prepared".into());
            }
            job.first_poll = false;
            if let Some(bytes) = task.advance(runtime, provider, &job.text)? {
                self.send_chat_input(runtime, &job.binding, bytes)?;
                task.submitted();
                Ok(true)
            } else {
                Ok(false)
            }
        })();
        let response = match step {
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
            Ok(true) => serde_json::to_string(&SuccessResponse {
                id: job.id,
                result: ResponseResult::Ok {},
            })
            .expect("serialize submission"),
            Err(error) => {
                job.failed.store(true, Ordering::Release);
                crate::server::client_commands::error_response(job.id, "attachment_failed", error)
            }
        };
        let _ = job.respond_to.send(response);
    }
}
