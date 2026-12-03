use super::*;
use crate::client::chat_images::{self, DraftImage};
use crate::client::{CHAT_THINKING_FRAMES, CHAT_THINKING_INTERVAL};
use crate::codex_transcript::{ChatRole, CodexChat};
use crossterm::event::{KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Paragraph, Widget, Wrap};
use std::{ops::Range, time::Instant};

mod images;
mod question;
use question::{OptionHit, Picker, PickerHit};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct ChatTarget {
    pane_id: String,
    binding: String,
}

pub(super) struct ChatHit {
    pub(super) target: ChatTarget,
    rect: Rect,
    supports_image_input: bool,
    thinking_rect: Rect,
    max_scroll: usize,
    picker: Option<PickerHit>,
}

struct Pending {
    id: u64,
    text: String,
    image_count: usize,
}

struct Draft {
    pending: Option<Pending>,
    images: Vec<DraftImage>,
    previews: images::ImagePreviews,
    editor: TextEditor,
    // Zero follows new messages as they arrive.
    scroll_from_bottom: usize,
    picker: Option<Picker>,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            editor: TextEditor::multiline(),
            pending: None,
            images: Vec::new(),
            previews: Default::default(),
            scroll_from_bottom: 0,
            picker: None,
        }
    }
}

#[derive(Default)]
pub(super) struct ChatState {
    pub(super) focused: Option<ChatTarget>,
    drafts: HashMap<ChatTarget, Draft>,
    thinking_frame: usize,
    pub(super) next_thinking_frame: Option<Instant>,
    pub(super) capture_answer_click: bool,
}

impl ChatState {
    pub(super) fn set_thinking_visible(&mut self, visible: bool, now: Instant) {
        if visible {
            self.next_thinking_frame
                .get_or_insert(now + CHAT_THINKING_INTERVAL);
        } else {
            self.next_thinking_frame = None;
            self.thinking_frame = 0;
        }
    }

    pub(super) fn reconcile(&mut self, snapshot: &ClientShellSnapshot, focus_changed: bool) {
        let exists = |target: &ChatTarget| {
            snapshot.panes.iter().any(|pane| {
                pane.pane_id == target.pane_id
                    && (snapshot.focused_tab_id.as_ref() != Some(&pane.tab_id)
                        || pane
                            .codex_chat
                            .as_ref()
                            .is_some_and(|chat| chat.binding == target.binding))
            })
        };
        self.drafts.retain(|target, _| exists(target));
        if self.focused.as_ref().is_some_and(|target| {
            !exists(target)
                || focus_changed && snapshot.focused_pane_id.as_ref() != Some(&target.pane_id)
        }) {
            self.focused = None;
        }
    }
}

fn panel_rect(pane: &crate::protocol::PaneSurfacePane, area: Rect) -> Option<Rect> {
    let mut chat = crate::ui::published_codex_chat_rect(pane)?;
    chat.x = chat.x.saturating_add(area.x);
    chat.y = chat.y.saturating_add(area.y);
    chat = chat.intersection(area);
    (chat.width >= 3 && chat.height >= 3).then_some(chat)
}

fn history<'a>(
    chat: &'a CodexChat,
    draft: &mut Draft,
    width: u16,
    palette: &Palette,
    thinking_frame: usize,
) -> (Paragraph<'a>, Option<Range<usize>>) {
    draft.previews.prepare(
        width,
        palette.panel_bg,
        chat.messages
            .iter()
            .flat_map(|message| &message.images)
            .chain(draft.images.iter().map(|image| &image.preview)),
    );
    let mut lines = Vec::new();
    let heading = Style::default()
        .fg(palette.subtext0)
        .add_modifier(Modifier::BOLD);
    for message in &chat.messages {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        let label = match message.role {
            ChatRole::User => "You",
            ChatRole::Assistant => chat.provider.label(),
            ChatRole::Activity => "Live",
        };
        lines.push(Line::styled(label, heading));
        if !message.text.is_empty() {
            lines.extend(message.text.split('\n').map(Line::raw));
        }
        for image in &message.images {
            lines.extend_from_slice(draft.previews.lines(image));
        }
    }
    let thinking_line = (chat.thinking && chat.question.is_none()).then(|| {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::styled(
            CHAT_THINKING_FRAMES[thinking_frame],
            Style::default().fg(palette.subtext0),
        ));
        lines.len() - 1
    });
    if !draft.images.is_empty() && draft.picker.is_none() {
        let count = draft.images.len();
        lines.push(Line::default());
        lines.push(Line::styled(format!("待发送 · {count} 张图片"), heading));
        for image in &draft.images {
            lines.extend_from_slice(draft.previews.lines(&image.preview));
        }
        lines.push(Line::styled("输入为空时按退格移除末图", heading));
    }
    let wrap = Wrap { trim: false };
    let thinking_rows_from_bottom = thinking_line.map(|index| {
        let wrapped_height =
            |line: &Line<'_>| Paragraph::new(line.clone()).wrap(wrap).line_count(width);
        let after: usize = lines[index + 1..].iter().map(wrapped_height).sum();
        after..after + wrapped_height(&lines[index])
    });
    (Paragraph::new(lines).wrap(wrap), thinking_rows_from_bottom)
}

pub(super) fn render(
    state: &mut ChatState,
    surface: &PaneSurfaceFrame,
    snapshot: &ClientShellSnapshot,
    frame: &mut FrameData,
    area: Rect,
    palette: &Palette,
    editing_enabled: bool,
) -> Vec<ChatHit> {
    let mut hits = Vec::new();
    for pane in &surface.panes {
        let Some(rect) = panel_rect(pane, area) else {
            continue;
        };
        let Some(chat) = snapshot
            .panes
            .iter()
            .find(|p| p.pane_id == pane.pane_id)
            .and_then(|p| p.codex_chat.as_ref())
        else {
            continue;
        };
        let target = ChatTarget {
            pane_id: pane.pane_id.clone(),
            binding: chat.binding.clone(),
        };
        let focused = editing_enabled && state.focused.as_ref() == Some(&target);
        let draft = state.drafts.entry(target.clone()).or_default();
        let mut buffer = Buffer::empty(rect);
        let style = Style::default().fg(palette.text).bg(palette.panel_bg);
        Block::default()
            .borders(Borders::LEFT)
            .style(style)
            .border_style(Style::default().fg(palette.overlay0))
            .render(rect, &mut buffer);
        let x = rect.x + 2;
        let width = rect.width.saturating_sub(2);
        let title = Style::default()
            .fg(palette.text)
            .add_modifier(Modifier::BOLD);
        buffer.set_stringn(
            x,
            rect.y,
            format!("{} Chat", chat.provider.label()),
            usize::from(width),
            title,
        );
        let mut body = Rect::new(x, rect.y + 1, width, rect.height.saturating_sub(2));
        let picker = chat.question.as_ref().map(|prompt| {
            let picker = draft.picker.get_or_insert_with(|| Picker::new(prompt));
            if picker.id != prompt.id {
                *picker = Picker::new(prompt);
            }
            let mut hit = question::render(prompt, picker, body, &mut buffer, palette);
            body.height = hit.rect.y.saturating_sub(body.y);
            for (index, option) in prompt.options.iter().enumerate() {
                if let Some(rect) =
                    question::native_option_rect(frame, area, pane, chat.provider, index, option)
                {
                    hit.options.push(OptionHit { index, rect });
                }
            }
            hit
        });
        if picker.is_none() {
            draft.picker = None;
        }
        let (content, thinking_rows) = history(chat, draft, width, palette, state.thinking_frame);
        let height = content.line_count(width);
        let max_scroll = height.saturating_sub(usize::from(body.height));
        draft.scroll_from_bottom = draft.scroll_from_bottom.min(max_scroll);
        let top = u16::try_from(max_scroll - draft.scroll_from_bottom).unwrap_or(u16::MAX);
        let thinking_rect = thinking_rows.map_or(Rect::default(), |rows| {
            let first = height
                .saturating_sub(rows.end)
                .saturating_sub(usize::from(top));
            let end = height
                .saturating_sub(rows.start)
                .saturating_sub(usize::from(top))
                .min(usize::from(body.height));
            if first >= end {
                return Rect::default();
            }
            let label_width = Line::raw(CHAT_THINKING_FRAMES[0]).width() as u16;
            Rect::new(
                body.x,
                body.y + first as u16,
                width.min(label_width),
                (end - first) as u16,
            )
        });
        content.scroll((top, 0)).render(body, &mut buffer);
        let editor = Rect::new(x, rect.bottom() - 1, width, 1);
        let cursor = if let Some(picker) = &draft.picker {
            if let Some(custom) = picker.custom.as_ref().filter(|_| picker.pending.is_none()) {
                let cursor =
                    text_editor::render(&mut buffer, editor, custom, style.bg(palette.surface0));
                if custom.is_empty() {
                    buffer.set_stringn(
                        editor.x,
                        editor.y,
                        "输入自定义回答 · Enter 提交",
                        usize::from(width),
                        style.bg(palette.surface0).fg(palette.subtext0),
                    );
                }
                cursor
            } else {
                let hint = if picker.pending.is_some() {
                    "正在提交回答…"
                } else if focused && chat.question.as_ref().is_some_and(|q| q.multi_select) {
                    "↑↓ 选择 · 空格或 Enter 确认"
                } else if focused {
                    "↑↓ 选择 · Enter 确认"
                } else {
                    "F6 选择回答"
                };
                buffer.set_stringn(
                    editor.x,
                    editor.y,
                    hint,
                    usize::from(width),
                    Style::default().fg(palette.subtext0),
                );
                None
            }
        } else {
            text_editor::render(
                &mut buffer,
                editor,
                &draft.editor,
                style.bg(palette.surface0),
            )
        };
        if picker.is_none() && draft.editor.is_empty() && !focused {
            buffer.set_stringn(
                editor.x,
                editor.y,
                "F6 · Message",
                usize::from(editor.width),
                Style::default().fg(palette.overlay0),
            );
        }
        for y in rect.y..rect.bottom() {
            let start = usize::from(y) * usize::from(frame.width) + usize::from(rect.x);
            for (i, cell) in frame.cells[start..start + usize::from(rect.width)]
                .iter_mut()
                .enumerate()
            {
                *cell =
                    crate::protocol::CellData::from_ratatui_cell(&buffer[(rect.x + i as u16, y)]);
            }
        }
        if focused {
            frame.cursor = cursor;
        }
        hits.push(ChatHit {
            target,
            rect,
            supports_image_input: chat.supports_image_input,
            thinking_rect,
            max_scroll,
            picker,
        });
    }
    hits
}

impl ClientShellState {
    pub(crate) fn tick_chat_thinking(&mut self, now: Instant) -> bool {
        if self
            .chat
            .next_thinking_frame
            .is_none_or(|deadline| now < deadline)
        {
            return false;
        }
        self.chat.thinking_frame = (self.chat.thinking_frame + 1) % CHAT_THINKING_FRAMES.len();
        self.chat.next_thinking_frame = Some(now + CHAT_THINKING_INTERVAL);
        true
    }

    pub(super) fn chat_input_active(&self) -> bool {
        self.chat.focused.is_some()
            && self.mode == ClientShellMode::Terminal
            && self.overlay.is_none()
            && self.popup_terminal_id.is_none()
            && !self.popup_pending
    }

    fn accepts_chat_image(&self) -> bool {
        self.chat_input_active()
            && self
                .chat
                .focused
                .as_ref()
                .and_then(|target| self.chat.drafts.get(target))
                .is_some_and(|draft| draft.picker.is_none())
    }

    fn add_chat_image(&mut self, image: Result<DraftImage, String>) {
        let Some(draft) = self
            .chat
            .focused
            .as_ref()
            .and_then(|target| self.chat.drafts.get_mut(target))
        else {
            return;
        };
        let result = image.and_then(|image| {
            chat_images::check_add(&draft.images, std::slice::from_ref(&image))?;
            draft.images.push(image);
            draft.scroll_from_bottom = 0;
            Ok(())
        });
        if let Err(reason) = result {
            self.set_endpoint_error(reason);
        }
    }

    pub(super) fn paste_chat_image(&mut self) -> bool {
        if !self.accepts_chat_image() {
            return false;
        }
        let Some(image) = crate::platform::read_clipboard_image() else {
            return false;
        };
        self.add_chat_image(DraftImage::new(&image.bytes));
        true
    }

    pub(crate) fn drop_chat_image(&mut self, text: &str) -> bool {
        if !self.accepts_chat_image() {
            return false;
        }
        let Some(path) = crate::client::clipboard_images::chat_image_path(text) else {
            return false;
        };
        if matches!(path.try_exists(), Ok(false)) {
            return false;
        }
        self.add_chat_image(DraftImage::from_path(&path));
        true
    }

    pub(super) fn insert_chat_text(&mut self, text: &str) -> bool {
        if !self.chat_input_active() {
            return false;
        }
        if let Some(draft) = self
            .chat
            .focused
            .as_ref()
            .and_then(|target| self.chat.drafts.get_mut(target))
        {
            if let Some(picker) = &mut draft.picker {
                if let Some(custom) = picker.custom.as_mut().filter(|_| picker.pending.is_none()) {
                    custom.insert(text);
                }
            } else {
                draft.editor.insert(text);
            }
        }
        true
    }

    pub(super) fn chat_key(
        &mut self,
        key: &crate::input::TerminalKey,
        outcome: &mut ClientShellInput,
    ) -> bool {
        if crate::client::desktop::is_native() {
            return false;
        }
        let toggle = key.code == KeyCode::F(6) && key.modifiers.is_empty();
        let Some(target) = self.chat.focused.clone() else {
            if toggle && key.kind == KeyEventKind::Press {
                let focused = self.focused_pane_id();
                if let Some(hit) = self
                    .hits
                    .chats
                    .iter()
                    .find(|hit| Some(&hit.target.pane_id) == focused.as_ref())
                {
                    self.chat.focused = Some(hit.target.clone());
                    outcome.repaint = true;
                    return true;
                }
            }
            return false;
        };
        if toggle || key.code == KeyCode::Esc {
            if key.kind == KeyEventKind::Press {
                let cancelled = key.code == KeyCode::Esc
                    && self
                        .chat
                        .drafts
                        .get_mut(&target)
                        .and_then(|draft| draft.picker.as_mut())
                        .is_some_and(|picker| {
                            picker.pending.is_none() && picker.custom.take().is_some()
                        });
                if !cancelled {
                    self.chat.focused = None;
                }
            }
        } else if let Some(hit) = self
            .hits
            .chats
            .iter()
            .find(|hit| hit.target == target)
            .and_then(|hit| hit.picker.as_ref())
        {
            if let Some(picker) = self
                .chat
                .drafts
                .get_mut(&target)
                .and_then(|draft| draft.picker.as_mut())
            {
                if let Some(option) = picker.handle_key(key, hit) {
                    let id = picker.id.clone();
                    let custom_text = picker.custom.as_ref().map(ToString::to_string);
                    self.choose_chat_answer(&target, &id, option, custom_text, outcome);
                }
            }
        } else if key.code == KeyCode::Enter && key.modifiers == KeyModifiers::empty() {
            if let Some(hit) = self
                .hits
                .chats
                .iter()
                .find(|hit| hit.target == target && key.kind == KeyEventKind::Press)
            {
                if let Some(draft) = self.chat.drafts.get_mut(&target) {
                    if !draft.images.is_empty() && !hit.supports_image_input {
                        self.set_endpoint_error(crate::client::CHAT_IMAGES_UNSUPPORTED);
                    } else if draft.editor.len() > crate::protocol::MAX_CHAT_INPUT {
                        self.set_endpoint_error("Message exceeds the 64 KiB limit.");
                    } else if draft.pending.is_none()
                        && (!draft.editor.trim().is_empty() || !draft.images.is_empty())
                    {
                        let request = crate::protocol::CodexChatSubmit {
                            pane_id: target.pane_id,
                            binding: target.binding,
                            text: draft.editor.to_string(),
                            images: draft
                                .images
                                .iter()
                                .map(|image| image.upload.clone())
                                .collect(),
                            request_id: crate::protocol::next_chat_request_id(),
                            answer: None,
                        };
                        outcome.requests.push(request.to_message());
                        draft.pending = Some(Pending {
                            id: request.request_id,
                            text: request.text,
                            image_count: request.images.len(),
                        });
                        draft.scroll_from_bottom = 0;
                    }
                }
            }
        } else if let Some(draft) = self.chat.drafts.get_mut(&target) {
            match key.code {
                KeyCode::Backspace if key.modifiers.is_empty() && draft.editor.is_empty() => {
                    if key.kind == KeyEventKind::Press
                        && draft.images.len() > draft.pending.as_ref().map_or(0, |p| p.image_count)
                    {
                        draft.images.pop();
                    }
                }
                KeyCode::Enter if key.modifiers == KeyModifiers::SHIFT => {
                    draft.editor.insert("\n");
                }
                KeyCode::PageUp | KeyCode::PageDown => {
                    if let Some(hit) = self.hits.chats.iter().find(|hit| hit.target == target) {
                        let rows = usize::from(hit.rect.height.saturating_sub(2));
                        draft.scroll_from_bottom = if key.code == KeyCode::PageUp {
                            draft
                                .scroll_from_bottom
                                .saturating_add(rows)
                                .min(hit.max_scroll)
                        } else {
                            draft.scroll_from_bottom.saturating_sub(rows)
                        };
                    }
                }
                _ => {
                    draft.editor.handle_key(key);
                }
            }
        }
        outcome.repaint = true;
        true
    }

    fn choose_chat_answer(
        &mut self,
        target: &ChatTarget,
        id: &str,
        option: usize,
        custom_text: Option<String>,
        outcome: &mut ClientShellInput,
    ) {
        let question = self
            .snapshot
            .as_deref()
            .and_then(|snapshot| snapshot.panes.iter().find(|p| p.pane_id == target.pane_id))
            .and_then(|p| p.codex_chat.as_ref())
            .filter(|chat| chat.binding == target.binding)
            .and_then(|chat| chat.question.as_ref());
        let Some(question) = question.filter(|q| {
            q.id == id && option < q.options.len() && crate::client::chat_option_enabled(q, option)
        }) else {
            return;
        };
        let Some(picker) = self
            .chat
            .drafts
            .get_mut(target)
            .and_then(|draft| draft.picker.as_mut())
        else {
            return;
        };
        if picker.id != id || picker.pending.is_some() {
            return;
        }
        picker.selected = option;
        if question.custom_option == Some(option) {
            let Some(text) = custom_text.as_ref() else {
                picker.custom.get_or_insert_with(TextEditor::default);
                self.chat.focused = Some(target.clone());
                return;
            };
            if text.trim().is_empty() {
                return;
            }
        } else {
            picker.custom = None;
        }
        let answer = crate::protocol::CodexChatAnswer {
            question_id: id.to_owned(),
            option,
            custom_text,
        };
        picker.pending = Some(answer.clone());
        outcome.requests.push(crate::protocol::codex_chat_answer(
            target.pane_id.clone(),
            target.binding.clone(),
            answer,
        ));
    }

    pub(crate) fn codex_chat_answer_result(
        &mut self,
        pane_id: &str,
        binding: &str,
        answer: &crate::protocol::CodexChatAnswer,
        error: Option<&str>,
    ) -> bool {
        let target = ChatTarget {
            pane_id: pane_id.to_owned(),
            binding: binding.to_owned(),
        };
        let Some(picker) = self
            .chat
            .drafts
            .get_mut(&target)
            .and_then(|draft| draft.picker.as_mut())
        else {
            return false;
        };
        if picker.id != answer.question_id || picker.pending.as_ref() != Some(answer) {
            return false;
        }
        if let Some(reason) = error {
            picker.pending = None;
            self.set_endpoint_error(reason);
        }
        true
    }

    pub(crate) fn codex_chat_submit_result(
        &mut self,
        request: &crate::protocol::CodexChatSubmit,
        error: Option<&str>,
    ) -> bool {
        let target = ChatTarget {
            pane_id: request.pane_id.clone(),
            binding: request.binding.clone(),
        };
        let Some(draft) = self.chat.drafts.get_mut(&target) else {
            return false;
        };
        let matched = draft.pending.as_ref().is_some_and(|p| {
            p.id == request.request_id
                || (request.request_id == 0 && p.image_count == 0 && p.text == request.text)
        });
        if !matched {
            return false;
        }
        let pending = draft.pending.take().expect("matched pending request");
        if let Some(reason) = error {
            self.set_endpoint_error(reason);
        } else {
            draft.images.drain(..pending.image_count);
            if draft.editor.as_str() == pending.text {
                draft.editor.clear();
            }
        }
        true
    }

    pub(super) fn chat_mouse(&mut self, mouse: MouseEvent, outcome: &mut ClientShellInput) -> bool {
        let point = (mouse.column, mouse.row);
        if self.mode == ClientShellMode::Terminal
            && mouse.modifiers.is_empty()
            && mouse.kind == MouseEventKind::Down(MouseButton::Left)
        {
            let answer = self.hits.chats.iter().find_map(|hit| {
                let picker = hit.picker.as_ref()?;
                let option = picker
                    .options
                    .iter()
                    .find(|option| contains(option.rect, point))?;
                Some((
                    hit.target.clone(),
                    picker.id.clone(),
                    option.index,
                    contains(hit.rect, point),
                ))
            });
            if let Some((target, id, index, in_chat)) = answer {
                self.chat.focused =
                    (in_chat && !crate::client::desktop::is_native()).then(|| target.clone());
                self.selection = None;
                self.chat.capture_answer_click = true;
                if self.focused_pane_id().as_ref() != Some(&target.pane_id) {
                    self.push_endpoint_method(
                        crate::api::schema::Method::PaneFocus(crate::api::schema::PaneTarget {
                            pane_id: target.pane_id.clone(),
                        }),
                        outcome,
                    );
                }
                if let Some(host) = crate::client::desktop::current() {
                    host.choose_chat_option(
                        self.active_endpoint_id.clone(),
                        target.pane_id,
                        target.binding,
                        id,
                        index,
                    );
                } else {
                    self.choose_chat_answer(&target, &id, index, None, outcome);
                }
                outcome.repaint = true;
                return true;
            }
        }
        let Some(hit) = self.hits.chats.iter().find(|hit| contains(hit.rect, point)) else {
            if matches!(mouse.kind, MouseEventKind::Down(_)) {
                outcome.repaint |= self.chat.focused.take().is_some();
            }
            return false;
        };
        if self.mode != ClientShellMode::Terminal || crate::client::desktop::is_native() {
            return true;
        }
        let target = hit.target.clone();
        let draft = self.chat.drafts.entry(target.clone()).or_default();
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.chat.focused = Some(target.clone());
                self.selection = None;
                if self.focused_pane_id().as_ref() != Some(&target.pane_id) {
                    self.push_endpoint_method(
                        crate::api::schema::Method::PaneFocus(crate::api::schema::PaneTarget {
                            pane_id: target.pane_id,
                        }),
                        outcome,
                    );
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let amount = if mouse.kind == MouseEventKind::ScrollUp {
                    -3
                } else {
                    3
                };
                if let Some(picker) = draft
                    .picker
                    .as_mut()
                    .filter(|_| hit.picker.as_ref().is_some_and(|p| contains(p.rect, point)))
                {
                    picker.scroll(amount);
                } else {
                    draft.scroll_from_bottom = draft
                        .scroll_from_bottom
                        .saturating_add_signed(-amount)
                        .min(hit.max_scroll);
                }
            }
            _ => return true,
        }
        outcome.repaint = true;
        true
    }

    fn can_show_desktop_chats(&self, cols: u16, rows: u16) -> bool {
        self.overlay.is_none()
            && !self.popup_pending
            && self.popup_terminal_id.is_none()
            && self.mode == ClientShellMode::Terminal
            && self.endpoint_error.is_none()
            && self.config_diagnostic.is_none()
            && self.copy_feedback.is_none()
            && self.endpoint_status(&self.active_endpoint_id) == Some(ClientEndpointStatus::Online)
            && self.last_composed_size == Some((cols, rows))
    }

    pub(super) fn update_thinking_visibility(
        &mut self,
        cols: u16,
        rows: u16,
        occlusion: &crate::kitty_graphics::surface::Occlusion,
        now: Instant,
    ) {
        let native =
            crate::client::desktop::current().is_some() && self.can_show_desktop_chats(cols, rows);
        let visible = self.hits.chats.iter().any(|hit| {
            (!native
                || !hit
                    .rect
                    .intersection(self.hits.notification_toast)
                    .is_empty())
                && occlusion.any_cell_visible(hit.thinking_rect)
        });
        self.chat.set_thinking_visible(visible, now);
    }

    pub(crate) fn desktop_chat_panels(
        &self,
        cols: u16,
        rows: u16,
    ) -> Vec<crate::client::desktop::DesktopChatPanel> {
        if !self.can_show_desktop_chats(cols, rows) {
            return Vec::new();
        }
        let Some(snapshot) = self.snapshot.as_deref() else {
            return Vec::new();
        };
        self.hits
            .chats
            .iter()
            .filter(|hit| {
                hit.rect
                    .intersection(self.hits.notification_toast)
                    .is_empty()
            })
            .filter_map(|hit| {
                let chat = snapshot
                    .panes
                    .iter()
                    .find(|pane| pane.pane_id == hit.target.pane_id)?
                    .codex_chat
                    .as_ref()
                    .filter(|chat| chat.binding == hit.target.binding)?;
                Some(crate::client::desktop::DesktopChatPanel {
                    focused: snapshot.focused_pane_id.as_ref() == Some(&hit.target.pane_id),
                    endpoint_id: self.active_endpoint_id.clone(),
                    pane_id: hit.target.pane_id.clone(),
                    binding: chat.binding.clone(),
                    rect: hit.rect,
                    provider: chat.provider,
                    supports_image_input: chat.supports_image_input,
                    thinking: chat.thinking,
                    messages: chat.messages.clone(),
                    question: chat.question.clone(),
                })
            })
            .collect()
    }
}
