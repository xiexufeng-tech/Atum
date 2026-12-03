use super::*;
use crate::codex_transcript::ChatProvider;
use crate::protocol::{ChatImageUpload, CodexChatSubmit};

#[derive(Debug)]
pub(crate) struct PendingChatImages {
    paths: Vec<PathBuf>,
    pasted: usize,
    deadline: Instant,
    input_time: Option<Instant>,
    clearing_startup_path: bool,
}

fn only_image_markers(mut text: &str, count: usize) -> bool {
    let mut previous: Option<u32> = None;
    for _ in 0..count {
        let Some((number, rest)) = text.strip_prefix("[Image#").and_then(|s| s.split_once(']'))
        else {
            return false;
        };
        let Ok(number) = number.parse::<u32>() else {
            return false;
        };
        if number == 0 || previous.is_some_and(|n| n.checked_add(1) != Some(number)) {
            return false;
        }
        previous = Some(number);
        text = rest;
    }
    count > 0 && text.is_empty()
}

fn stage_uploads(client_id: u64, uploads: &[ChatImageUpload]) -> Result<Vec<PathBuf>, String> {
    use base64::engine::general_purpose::STANDARD;
    let mut total = 0;
    let mut paths = Vec::new();
    let result = uploads.iter().try_for_each(|upload| {
        let remaining = protocol::MAX_CLIPBOARD_IMAGE_PAYLOAD - total;
        if upload.data_base64.len() > remaining.div_ceil(3) * 4 {
            return Err("图片总大小超过 16 MiB。".to_owned());
        }
        let bytes = STANDARD
            .decode(&upload.data_base64)
            .map_err(|_| "图片编码无效。")?;
        if bytes.len() > remaining {
            return Err("图片总大小超过 16 MiB。".into());
        }
        let extension = match image::guess_format(&bytes) {
            Ok(image::ImageFormat::Png) => "png",
            Ok(image::ImageFormat::Jpeg) => "jpg",
            Ok(image::ImageFormat::Gif) => "gif",
            Ok(image::ImageFormat::WebP) => "webp",
            Ok(image::ImageFormat::Bmp) => "bmp",
            _ => return Err("无法识别附件的图片格式。".into()),
        };
        let staged = crate::server::clipboard_image::stage(client_id, extension, &bytes)
            .map_err(|err| format!("保存图片附件失败：{err}"))?;
        paths.push(staged.path);
        total += bytes.len();
        Ok(())
    });
    if let Err(error) = result {
        crate::server::clipboard_image::remove_files(paths);
        return Err(error);
    }
    Ok(paths)
}

impl HeadlessServer {
    pub(super) fn start_chat_images(
        &self,
        client_id: u64,
        request: &mut CodexChatSubmit,
    ) -> Result<PendingChatImages, String> {
        if request.images.len() > protocol::MAX_CHAT_IMAGES
            || request.request_id == 0
            || request.answer.is_some()
        {
            return Err("图片请求无效，每条消息最多附带四张图片。".into());
        }
        let runtime = self.chat_target(client_id, request)?;
        self.check_chat_composer(request, runtime)?;
        // agy leaves staged media in its editor when Enter is pressed without text.
        if ChatProvider::from_binding(&request.binding) == ChatProvider::Antigravity
            && request.text.trim().is_empty()
        {
            return Err("agy 发送图片时需要文字。请在 Chat 中补充说明后再发送。".into());
        }
        let paths = stage_uploads(client_id, &std::mem::take(&mut request.images))?;
        // Codex can read a staged file after the client disconnects. The shared
        // staging directory expires old files independently of client lifetime.
        Ok(PendingChatImages {
            paths,
            pasted: 0,
            input_time: None,
            clearing_startup_path: false,
            deadline: Instant::now() + Duration::from_secs(12),
        })
    }

    pub(super) fn poll_chat_images(
        &mut self,
        client_id: u64,
        request: CodexChatSubmit,
        mut pending: PendingChatImages,
    ) {
        let result = self.advance_chat_images(client_id, &request, &mut pending);
        match result {
            Ok(false) => {
                let tx = self.server_event_tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let _ = tx
                        .send(ServerEvent::PollChatImages {
                            client_id,
                            request,
                            pending,
                        })
                        .await;
                });
            }
            result => {
                if result.is_err() {
                    crate::server::clipboard_image::remove_files(
                        pending.paths.split_off(pending.pasted),
                    );
                }
                self.chat_receipt(client_id, request, result.err());
            }
        }
    }

    fn advance_chat_images(
        &self,
        client_id: u64,
        request: &CodexChatSubmit,
        pending: &mut PendingChatImages,
    ) -> Result<bool, String> {
        let runtime = self.chat_target(client_id, request)?;
        if Instant::now() >= pending.deadline {
            return Err("智能体未确认图片附件。请检查左侧输入框，再重试。".into());
        }
        let provider = ChatProvider::from_binding(&request.binding);
        if pending.pasted > 0 && runtime.chat_input_time() != pending.input_time {
            return Err("左侧输入已更改。请检查终端中的附件后再发送。".into());
        }
        if pending.clearing_startup_path {
            if !runtime.chat_composer_empty(provider) {
                return Ok(false);
            }
            pending.pasted = 0;
            pending.clearing_startup_path = false;
        } else if pending.pasted > 0 {
            let Some(editor) = runtime.chat_attachment_editor(provider) else {
                return Ok(false);
            };
            let confirmed = match &editor {
                crate::pane::AttachmentEditor::Text(text) => {
                    only_image_markers(text, pending.pasted)
                }
                crate::pane::AttachmentEditor::MediaCount(count) => *count == pending.pasted,
            };
            if !confirmed {
                // Codex's provisional startup editor explicitly treats paths as text.
                // Remove only our unchanged path before replaying it to the real editor.
                if provider == ChatProvider::Codex
                    && pending.pasted == 1
                    && pending
                        .input_time
                        .is_some_and(|t| t.elapsed() >= Duration::from_secs(1))
                    && pending.paths[0].to_str().is_some_and(|s| {
                        matches!(&editor, crate::pane::AttachmentEditor::Text(text) if s.chars().filter(|c| !c.is_whitespace()).eq(text.chars()))
                    })
                {
                    runtime
                        .try_send_bytes(Bytes::from_static(b"\x15"))
                        .map_err(|_| "终端输入队列暂不可用。")?;
                    pending.clearing_startup_path = true;
                    pending.input_time = runtime.chat_input_time();
                }
                return Ok(false);
            }
        }
        if let Some(path) = pending.paths.get(pending.pasted) {
            let path = path.to_str().ok_or("临时图片路径不是有效的 UTF-8。")?;
            runtime
                .try_send_paste(path.into())
                .map_err(|_| "终端输入队列暂不可用。")?;
            pending.input_time = runtime.chat_input_time();
            pending.pasted += 1;
            return Ok(false);
        }
        let bytes = if request.text.is_empty() {
            let enter = crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            );
            runtime.encode_terminal_key(enter.into())
        } else {
            app::codex_chat_submission(runtime, &request.text)
        };
        self.send_chat_input(runtime, &request.binding, bytes.into())?;
        Ok(true)
    }

    pub(super) fn chat_receipt(
        &mut self,
        client_id: u64,
        mut request: CodexChatSubmit,
        error: Option<String>,
    ) {
        request.images.clear();
        let result = protocol::CodexChatResult { request, error };
        self.send_to_client(
            client_id,
            ServerMessage::EndpointControl {
                kind: protocol::CODEX_CHAT_RESULT.into(),
                data: serde_json::to_string(&result).expect("serialize chat acknowledgment"),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submits_only_after_every_native_attachment_is_present() {
        assert!(only_image_markers("[Image#1][Image#2]", 2));
        // Claude numbers attachments across successive turns.
        assert!(only_image_markers("[Image#7][Image#8]", 2));
        for draft in [
            "",
            "/tmp/image.png",
            "[Image#1]",
            "[Image#1][Image#3]",
            "[Image#1][Image#2]leftdraft",
        ] {
            assert!(!only_image_markers(draft, 2));
        }
    }
}
