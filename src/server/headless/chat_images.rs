use super::*;
use crate::codex_transcript::ChatProvider;
use crate::protocol::{ChatAttachmentKind, ChatAttachmentUpload, CodexChatSubmit};

#[derive(Debug)]
pub(crate) struct PendingChatImages {
    images: Vec<PathBuf>,
    files: Vec<(tempfile::TempDir, String)>,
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

impl Drop for PendingChatImages {
    fn drop(&mut self) {
        crate::server::clipboard_image::remove_files(self.images.split_off(self.pasted));
    }
}

impl PendingChatImages {
    pub(crate) fn stage(
        client_id: u64,
        provider: ChatProvider,
        text: &str,
        uploads: &[ChatAttachmentUpload],
    ) -> Result<Self, String> {
        use base64::engine::general_purpose::STANDARD;
        if uploads.is_empty() || uploads.len() > protocol::MAX_CHAT_ATTACHMENTS {
            return Err("每条附件消息需要 1 至 4 个附件。".into());
        }
        if text.len() > protocol::MAX_CHAT_INPUT
            || text
                .chars()
                .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
        {
            return Err("消息超过 64 KiB 或包含终端控制字符。".into());
        }
        if provider == ChatProvider::Antigravity
            && text.trim().is_empty()
            && uploads
                .iter()
                .all(|item| item.kind == ChatAttachmentKind::Image)
        {
            return Err("agy 发送图片时需要文字。请补充说明后再发送。".into());
        }
        let mut pending = Self {
            images: Vec::new(),
            files: Vec::new(),
            pasted: 0,
            deadline: Instant::now() + Duration::from_secs(12),
            input_time: None,
            clearing_startup_path: false,
        };
        let mut remaining = protocol::MAX_CLIPBOARD_IMAGE_PAYLOAD;
        for upload in uploads {
            if upload.data_base64.len() > remaining.div_ceil(3) * 4 {
                return Err("附件合计不能超过 16 MiB。".into());
            }
            let bytes = STANDARD
                .decode(&upload.data_base64)
                .map_err(|_| "附件编码无效。")?;
            remaining = remaining
                .checked_sub(bytes.len())
                .ok_or("附件合计不能超过 16 MiB。")?;
            match upload.kind {
                ChatAttachmentKind::File => {
                    let dir = crate::server::clipboard_image::stage_chat_file(&upload.name, &bytes)
                        .map_err(|e| format!("保存文件附件失败：{e}"))?;
                    pending.files.push((dir, upload.name.clone()));
                }
                ChatAttachmentKind::Image => {
                    let extension = match image::guess_format(&bytes) {
                        Ok(image::ImageFormat::Png) => "png",
                        Ok(image::ImageFormat::Jpeg) => "jpg",
                        Ok(image::ImageFormat::Gif) => "gif",
                        Ok(image::ImageFormat::WebP) => "webp",
                        Ok(image::ImageFormat::Bmp) => "bmp",
                        _ => return Err("无法识别附件的图片格式。".into()),
                    };
                    let staged =
                        crate::server::clipboard_image::stage(client_id, extension, &bytes)
                            .map_err(|e| format!("保存图片附件失败：{e}"))?;
                    pending.images.push(staged.path);
                }
            }
        }
        Ok(pending)
    }

    // Preserve paths until expiry so that the agent can open them after its turn starts.
    pub(crate) fn submitted(&mut self) {
        for (dir, _) in self.files.drain(..) {
            let _ = dir.keep();
        }
    }

    fn message_text(&self, text: &str) -> Result<String, String> {
        if self.files.is_empty() {
            return Ok(text.to_owned());
        }
        let mut message = text.to_owned();
        if !message.is_empty() {
            message.push_str("\n\n");
        }
        message.push_str("附件文件：");
        for (dir, name) in &self.files {
            let path = dir.path().join(name);
            let path = path.to_str().ok_or("临时文件路径不是有效的 UTF-8。")?;
            message.push('\n');
            message.push_str(&serde_json::to_string(path).map_err(|e| e.to_string())?);
        }
        Ok(message)
    }

    pub(crate) fn advance(
        &mut self,
        runtime: &crate::terminal::TerminalRuntime,
        provider: ChatProvider,
        text: &str,
    ) -> Result<Option<Bytes>, String> {
        if Instant::now() >= self.deadline {
            return Err("智能体未确认图片附件。请检查左侧输入框，再重试。".into());
        }
        if self.pasted > 0 && runtime.chat_input_time() != self.input_time {
            return Err("左侧输入已更改。请检查终端中的附件后再发送。".into());
        }
        if self.clearing_startup_path {
            if !runtime.chat_composer_empty(provider) {
                return Ok(None);
            }
            self.pasted = 0;
            self.clearing_startup_path = false;
        } else if self.pasted > 0 {
            let Some(editor) = runtime.chat_attachment_editor(provider) else {
                return Ok(None);
            };
            let confirmed = match &editor {
                crate::pane::AttachmentEditor::Text(text) => only_image_markers(text, self.pasted),
                crate::pane::AttachmentEditor::MediaCount(count) => *count == self.pasted,
            };
            if !confirmed {
                // Codex's provisional startup editor explicitly treats paths as text.
                // Remove only our unchanged path before replaying it to the real editor.
                if provider == ChatProvider::Codex
                    && self.pasted == 1
                    && self
                        .input_time
                        .is_some_and(|t| t.elapsed() >= Duration::from_secs(1))
                    && self.images[0].to_str().is_some_and(|s| {
                        matches!(&editor, crate::pane::AttachmentEditor::Text(text) if s.chars().filter(|c| !c.is_whitespace()).eq(text.chars()))
                    })
                {
                    runtime
                        .try_send_bytes(Bytes::from_static(b"\x15"))
                        .map_err(|_| "终端输入队列暂不可用。")?;
                    self.clearing_startup_path = true;
                    self.input_time = runtime.chat_input_time();
                }
                return Ok(None);
            }
        }
        if let Some(path) = self.images.get(self.pasted) {
            let path = path.to_str().ok_or("临时图片路径不是有效的 UTF-8。")?;
            runtime
                .try_send_paste(path.into())
                .map_err(|_| "终端输入队列暂不可用。")?;
            self.input_time = runtime.chat_input_time();
            self.pasted += 1;
            return Ok(None);
        }
        let message = self.message_text(text)?;
        let bytes = if message.is_empty() {
            let enter = crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            );
            runtime.encode_terminal_key(enter.into())
        } else {
            app::codex_chat_submission(runtime, &message)
        };
        Ok(Some(bytes.into()))
    }
}

impl HeadlessServer {
    pub(super) fn start_chat_images(
        &mut self,
        client_id: u64,
        request: &mut CodexChatSubmit,
    ) -> Result<PendingChatImages, String> {
        if request.request_id == 0 || request.answer.is_some() {
            return Err("附件请求无效。".into());
        }
        let runtime = self.chat_target(client_id, request)?;
        self.check_chat_composer(
            &request.pane_id,
            &request.binding,
            &request.text,
            true,
            runtime,
            false,
        )
        .map_err(|(_, text)| text)?;
        PendingChatImages::stage(
            client_id,
            ChatProvider::from_binding(&request.binding),
            &request.text,
            &std::mem::take(&mut request.images),
        )
        .inspect(|_| {
            self.chat_file_bindings.insert(request.binding.clone());
        })
    }

    pub(super) fn poll_chat_images(
        &mut self,
        client_id: u64,
        request: CodexChatSubmit,
        mut pending: PendingChatImages,
    ) {
        let result = self.chat_target(client_id, &request).and_then(|runtime| {
            self.check_chat_interaction(&request.pane_id, runtime, false)
                .map_err(|(_, text)| text)?;
            let Some(bytes) = pending.advance(
                runtime,
                ChatProvider::from_binding(&request.binding),
                &request.text,
            )?
            else {
                return Ok(false);
            };
            self.send_chat_input(runtime, &request.binding, bytes)?;
            pending.submitted();
            Ok(true)
        });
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
                self.chat_file_bindings.remove(&request.binding);
                self.chat_receipt(client_id, request, result.err());
            }
        }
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
    fn different_hosts_and_duplicate_names_use_independent_copies_for_every_provider() {
        use base64::engine::general_purpose::STANDARD;
        let file = |bytes: &[u8]| ChatAttachmentUpload {
            name: "同名 notes.md".into(),
            kind: ChatAttachmentKind::File,
            data_base64: STANDARD.encode(bytes),
        };
        for provider in [
            ChatProvider::Codex,
            ChatProvider::Claude,
            ChatProvider::Antigravity,
        ] {
            let mut turn =
                PendingChatImages::stage(11, provider, "", &[file(b"one"), file(b"two")]).unwrap();
            let paths: Vec<_> = turn
                .files
                .iter()
                .map(|(dir, name)| dir.path().join(name))
                .collect();
            assert_ne!(paths[0].parent(), paths[1].parent());
            let message = turn.message_text("read").unwrap();
            for (path, bytes) in paths.iter().zip([b"one", b"two"]) {
                assert_eq!(path.file_name().unwrap(), "同名 notes.md");
                assert!(message.contains(path.to_str().unwrap()));
                assert_eq!(std::fs::read(path).unwrap(), bytes);
            }
            turn.submitted();
            drop(turn);
            for path in paths {
                assert!(path.exists());
                std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
            }
        }
        let cancelled =
            PendingChatImages::stage(12, ChatProvider::Claude, "", &[file(b"cancel")]).unwrap();
        let path = cancelled.files[0].0.path().to_owned();
        drop(cancelled);
        assert!(!path.exists());
    }

    #[test]
    fn endpoint_rejects_unsafe_names_and_oversized_uploads() {
        use base64::engine::general_purpose::STANDARD;
        let mut file = ChatAttachmentUpload {
            name: String::new(),
            kind: ChatAttachmentKind::File,
            data_base64: STANDARD.encode(b"x"),
        };
        for name in ["../outside", "a/b", "..", "line\nbreak", "a\\b", ""] {
            file.name = name.into();
            assert!(PendingChatImages::stage(
                5,
                ChatProvider::Codex,
                "",
                std::slice::from_ref(&file)
            )
            .is_err());
        }
        file.name = "notes".into();
        assert!(
            PendingChatImages::stage(5, ChatProvider::Codex, "", &vec![file.clone(); 5]).is_err()
        );
        file.data_base64 = "A".repeat(protocol::MAX_CLIPBOARD_IMAGE_PAYLOAD.div_ceil(3) * 4 + 1);
        assert!(PendingChatImages::stage(5, ChatProvider::Claude, "", &[file]).is_err());
        let legacy: ChatAttachmentUpload =
            serde_json::from_str(r#"{"data_base64":"abc="}"#).unwrap();
        assert_eq!(legacy.kind, ChatAttachmentKind::Image);
    }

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
