use super::*;
use crate::client::chat_images::{self, DraftAttachment};
use crate::client::{CHAT_THINKING_FRAMES, CHAT_THINKING_INTERVAL};
use crate::codex_transcript::{ChatRole, CodexChat};
use crossterm::event::{KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Paragraph, Widget, Wrap};
use std::{ops::Range, time::Instant};

mod controls;
mod history;
mod images;
use crate::api::schema::AgentControlKind;
use crate::client::chat_controls::{ChatControlAction, ChatControls};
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
    supports_file_input: bool,
    controls: Vec<(Rect, AgentControlKind)>,
    thinking_rect: Rect,
    attach_rect: Rect,
    max_scroll: usize,
    picker: Option<PickerHit>,
}

struct Pending {
    id: u64,
    text: String,
    attachment_count: usize,
}

struct Draft {
    history: history::History,
    controls: ChatControls,
    pending: Option<Pending>,
    attachments: Vec<DraftAttachment>,
    attachment_path: Option<TextEditor>,
    previews: images::ImagePreviews,
    editor: TextEditor,
    // Zero follows new messages as they arrive.
    scroll_from_bottom: usize,
    picker: Option<Picker>,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            history: Default::default(),
            controls: ChatControls::default(),
            editor: TextEditor::multiline(),
            pending: None,
            attachments: Vec::new(),
            attachment_path: None,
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
        self.drafts.retain(|target, draft| {
            if let Some(chat) = snapshot
                .panes
                .iter()
                .find(|pane| pane.pane_id == target.pane_id)
                .and_then(|pane| pane.codex_chat.as_ref())
                .filter(|chat| chat.binding == target.binding)
            {
                let approval = chat
                    .control
                    .as_ref()
                    .and_then(|state| state.approval.as_ref());
                if draft.controls.accepted_approval.as_ref() != approval.map(|menu| &menu.token) {
                    draft.controls.accepted_approval = None;
                }
                if approval.is_some()
                    || chat.question.is_some()
                    || draft.controls.menu.as_ref().is_some_and(|(kind, _)| {
                        *kind == AgentControlKind::Effort
                            && !crate::client::chat_controls::effort_editable(chat)
                    })
                {
                    draft.controls.menu = None;
                }
            }
            exists(target)
        });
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
    draft: &'a mut Draft,
    width: u16,
    palette: &Palette,
    thinking_frame: usize,
) -> (Vec<Line<'a>>, Option<Range<usize>>) {
    let messages = draft.history.rows(&chat.messages);
    draft.previews.prepare(
        width,
        palette.panel_bg,
        messages.iter().flat_map(|message| &message.images).chain(
            draft
                .attachments
                .iter()
                .filter_map(|item| item.preview.as_ref()),
        ),
    );
    let mut lines = Vec::new();
    let heading = Style::default()
        .fg(palette.subtext0)
        .add_modifier(Modifier::BOLD);
    for message in messages {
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
            for mut line in message.text.split('\n') {
                // A single native JSONL record can contain megabytes of text.
                // Each paragraph fragment must fit Ratatui's u16 row offset.
                while line.len() > u16::MAX as usize {
                    let end = line.floor_char_boundary(u16::MAX as usize);
                    lines.push(Line::raw(&line[..end]));
                    line = &line[end..];
                }
                lines.push(Line::raw(line));
            }
        }
        for image in &message.images {
            lines.extend_from_slice(draft.previews.lines(image));
        }
    }
    let thinking_line = (chat.thinking && draft.picker.is_none()).then(|| {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::styled(
            CHAT_THINKING_FRAMES[thinking_frame],
            Style::default().fg(palette.subtext0),
        ));
        lines.len() - 1
    });
    if !draft.attachments.is_empty() && draft.picker.is_none() {
        let count = draft.attachments.len();
        lines.push(Line::default());
        lines.push(Line::styled(format!("待发送 · {count} 个附件"), heading));
        for (index, item) in draft.attachments.iter().enumerate() {
            lines.push(Line::raw(format!("{}  {}", index + 1, item.label())));
            if let Some(preview) = &item.preview {
                lines.extend_from_slice(draft.previews.lines(preview));
            }
        }
        lines.push(Line::styled("Alt+1…4 移除指定附件 · 退格移除末项", heading));
    }
    let wrap = Wrap { trim: false };
    let thinking_rows_from_bottom = thinking_line.map(|index| {
        let wrapped_height =
            |line: &Line<'_>| Paragraph::new(line.clone()).wrap(wrap).line_count(width);
        let after: usize = lines[index + 1..].iter().map(wrapped_height).sum();
        after..after + wrapped_height(&lines[index])
    });
    (lines, thinking_rows_from_bottom)
}

/// Scroll offsets for a complete transcript can exceed the terminal widget's u16 limit.
/// Accumulate rows from the bottom, then hand the widget only the visible lines.
fn history_viewport(
    lines: Vec<Line<'_>>,
    body: Rect,
    scroll_from_bottom: usize,
) -> (Paragraph<'_>, usize, usize) {
    let wrap = Wrap { trim: false };
    let mut line_range = lines.len()..lines.len();
    let mut local_scroll = 0;
    let mut total: usize = 0;
    let viewport_end = scroll_from_bottom.saturating_add(usize::from(body.height));
    for (index, line) in lines.iter().enumerate().rev() {
        let rows = Paragraph::new(line.clone())
            .wrap(wrap)
            .line_count(body.width);
        let from_bottom = total;
        total += rows;
        if total > scroll_from_bottom && from_bottom < viewport_end {
            if line_range.is_empty() {
                line_range.end = index + 1;
            }
            line_range.start = index;
            local_scroll = total.saturating_sub(viewport_end);
        }
    }
    let max_scroll = total.saturating_sub(usize::from(body.height));
    if scroll_from_bottom > max_scroll {
        return (Paragraph::new(lines).wrap(wrap), total, 0);
    }
    let lines: Vec<_> = lines
        .into_iter()
        .skip(line_range.start)
        .take(line_range.len())
        .collect();
    let paragraph = Paragraph::new(lines)
        .wrap(wrap)
        .scroll((local_scroll as u16, 0));
    (paragraph, total, max_scroll - scroll_from_bottom)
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
        let bar = draft.controls.bar(chat);
        let controls = if let Some(bar) = bar.as_ref().filter(|_| body.height >= 2) {
            controls::toolbar(
                bar,
                &mut body,
                &mut buffer,
                style.bg(palette.surface0),
                style.fg(palette.subtext0),
            )
        } else {
            Vec::new()
        };
        let read_only = bar
            .as_ref()
            .and_then(|bar| bar.effort_read_only_reason.as_ref())
            .map(|reason| format!("思考程度只读 · {reason}"));
        for text in [
            draft.history.error.as_deref(),
            draft.controls.error.as_deref(),
            read_only.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if body.height < 2 {
                break;
            }
            let message = Paragraph::new(text)
                .wrap(Wrap { trim: false })
                .style(style.fg(palette.subtext0));
            let rows = message.line_count(width).min(usize::from(body.height / 2)) as u16;
            message.render(Rect::new(x, body.y, width, rows), &mut buffer);
            body.y += rows;
            body.height -= rows;
        }
        let control_prompt = draft.controls.question(chat);
        let prompt = control_prompt.as_ref().or(chat.question.as_ref());
        let picker = prompt.map(|prompt| {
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
        let scroll_from_bottom = draft.scroll_from_bottom;
        let (lines, thinking_rows) = history(chat, draft, width, palette, state.thinking_frame);
        let (content, height, top) = history_viewport(lines, body, scroll_from_bottom);
        let max_scroll = height.saturating_sub(usize::from(body.height));
        let scroll_from_bottom = scroll_from_bottom.min(max_scroll);
        let thinking_rect = thinking_rows.map_or(Rect::default(), |rows| {
            let first = height.saturating_sub(rows.end).saturating_sub(top);
            let end = height
                .saturating_sub(rows.start)
                .saturating_sub(top)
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
        content.render(body, &mut buffer);
        draft.scroll_from_bottom = scroll_from_bottom;
        let mut editor = Rect::new(x, rect.bottom() - 1, width, 1);
        let mut attach_rect = Rect::default();
        if picker.is_none() && chat.supports_file_input && width >= 4 {
            attach_rect = Rect::new(x, editor.y, 3, 1);
            buffer.set_stringn(x, editor.y, "＋", 2, title);
            editor.x += 3;
            editor.width -= 3;
        }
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
                let hint = if draft.controls.pending {
                    "正在处理…"
                } else if picker.pending.is_some() {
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
        } else if let Some(path) = &draft.attachment_path {
            let cursor = text_editor::render(&mut buffer, editor, path, style.bg(palette.surface0));
            if path.is_empty() {
                buffer.set_stringn(
                    editor.x,
                    editor.y,
                    "文件路径 · Enter 添加 · Esc 取消",
                    usize::from(editor.width),
                    style.fg(palette.subtext0),
                );
            }
            cursor
        } else {
            text_editor::render(
                &mut buffer,
                editor,
                &draft.editor,
                style.bg(palette.surface0),
            )
        };
        if picker.is_none() && draft.controls.pending {
            buffer.set_stringn(
                editor.x,
                editor.y,
                "正在读取选项…",
                usize::from(width),
                style.bg(palette.surface0),
            );
        } else if picker.is_none()
            && draft.attachment_path.is_none()
            && draft.editor.is_empty()
            && !focused
        {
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
            supports_file_input: chat.supports_file_input,
            controls,
            thinking_rect,
            attach_rect,
            max_scroll,
            picker,
        });
    }
    hits
}

impl ClientShellState {
    pub(crate) fn poll_chat_history(&mut self) -> bool {
        let mut changed = false;
        for draft in self.chat.drafts.values_mut() {
            changed |= draft.history.complete();
        }
        changed
    }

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

    fn add_chat_attachment(&mut self, image: Result<DraftAttachment, String>) {
        let Some(draft) = self
            .chat
            .focused
            .as_ref()
            .and_then(|target| self.chat.drafts.get_mut(target))
        else {
            return;
        };
        let result = image.and_then(|image| {
            chat_images::check_add(&draft.attachments, std::slice::from_ref(&image))?;
            draft.attachments.push(image);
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
        self.add_chat_attachment(DraftAttachment::new(&image.bytes));
        true
    }

    pub(crate) fn drop_chat_image(&mut self, text: &str) -> bool {
        if !self.accepts_chat_image()
            || self
                .chat
                .focused
                .as_ref()
                .and_then(|target| self.chat.drafts.get(target))
                .is_some_and(|draft| draft.attachment_path.is_some())
        {
            return false;
        }
        let Some(path) = crate::client::clipboard_images::chat_attachment_path(text) else {
            return false;
        };
        if matches!(path.try_exists(), Ok(false)) {
            return false;
        }
        self.add_chat_path(&path);
        true
    }

    fn add_chat_path(&mut self, path: &std::path::Path) {
        let Some(draft) = self
            .chat
            .focused
            .as_ref()
            .and_then(|target| self.chat.drafts.get(target))
        else {
            return;
        };
        if draft.attachments.len() >= crate::protocol::MAX_CHAT_ATTACHMENTS {
            self.set_endpoint_error("每条消息最多添加 4 个附件。");
            return;
        }
        let remaining = crate::protocol::MAX_CLIPBOARD_IMAGE_PAYLOAD
            - draft
                .attachments
                .iter()
                .map(|item| item.byte_len)
                .sum::<usize>();
        self.add_chat_attachment(DraftAttachment::from_path(path, remaining));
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
            } else if let Some(path) = &mut draft.attachment_path {
                path.insert(text);
            } else {
                draft.editor.insert(text);
            }
        }
        true
    }

    fn attachment_key(&mut self, target: &ChatTarget, key: &crate::input::TerminalKey) -> bool {
        let Some(draft) = self
            .chat
            .drafts
            .get_mut(target)
            .filter(|draft| draft.picker.is_none() && draft.controls.menu.is_none())
        else {
            return false;
        };
        if let Some(path) = draft.attachment_path.as_mut() {
            if key.kind == KeyEventKind::Press {
                match key.code {
                    KeyCode::Esc => draft.attachment_path = None,
                    KeyCode::Enter => {
                        let path = crate::client::clipboard_images::entered_attachment_path(path);
                        draft.attachment_path = None;
                        if let Some(path) = path {
                            self.add_chat_path(&path);
                        }
                    }
                    _ => {
                        path.handle_key(key);
                    }
                }
            }
            return true;
        }
        let open = matches!(key.code, KeyCode::Char('+') | KeyCode::Char('＋'))
            && draft.editor.is_empty()
            || key.code == KeyCode::Char('o') && key.modifiers == KeyModifiers::CONTROL;
        if open
            && key.kind == KeyEventKind::Press
            && self
                .hits
                .chats
                .iter()
                .any(|hit| &hit.target == target && hit.supports_file_input)
        {
            draft.attachment_path = Some(TextEditor::default());
            return true;
        }
        if let KeyCode::Char(number @ '1'..='4') = key.code {
            if key.modifiers == KeyModifiers::ALT && key.kind == KeyEventKind::Press {
                let index = number as usize - '1' as usize;
                if index < draft.attachments.len()
                    && index >= draft.pending.as_ref().map_or(0, |p| p.attachment_count)
                {
                    draft.attachments.remove(index);
                }
                return true;
            }
        }
        false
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
        if self.attachment_key(&target, key) {
            outcome.repaint = true;
            return true;
        }
        let kind = match key.code {
            KeyCode::F(7) => Some(AgentControlKind::Model),
            KeyCode::F(8) => Some(AgentControlKind::Permission),
            KeyCode::F(9) => Some(AgentControlKind::Effort),
            _ => None,
        };
        if let Some(kind) = kind.filter(|_| key.modifiers.is_empty()) {
            if key.kind == KeyEventKind::Press {
                self.chat_control(&target, ChatControlAction::Open(kind), outcome);
            }
        } else if key.code == KeyCode::Esc
            && self
                .chat
                .drafts
                .get(&target)
                .is_some_and(|draft| draft.controls.menu.is_some())
        {
            if key.kind == KeyEventKind::Press {
                self.chat_control(&target, ChatControlAction::Close, outcome);
            }
        } else if toggle || key.code == KeyCode::Esc {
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
                    if draft.controls.pending {
                        return true;
                    } else if !hit.supports_image_input
                        && draft.attachments.iter().any(|item| item.preview.is_some())
                    {
                        self.set_endpoint_error(crate::client::CHAT_IMAGES_UNSUPPORTED);
                    } else if !hit.supports_file_input
                        && draft.attachments.iter().any(|item| item.preview.is_none())
                    {
                        self.set_endpoint_error(crate::client::CHAT_FILES_UNSUPPORTED);
                    } else if draft.editor.len() > crate::protocol::MAX_CHAT_INPUT {
                        self.set_endpoint_error("Message exceeds the 64 KiB limit.");
                    } else if draft.pending.is_none()
                        && (!draft.editor.trim().is_empty() || !draft.attachments.is_empty())
                    {
                        let request = crate::protocol::CodexChatSubmit {
                            pane_id: target.pane_id,
                            binding: target.binding,
                            text: draft.editor.to_string(),
                            images: draft
                                .attachments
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
                            attachment_count: request.images.len(),
                        });
                        draft.scroll_from_bottom = 0;
                    }
                }
            }
        } else if let Some(draft) = self.chat.drafts.get_mut(&target) {
            match key.code {
                KeyCode::Backspace if key.modifiers.is_empty() && draft.editor.is_empty() => {
                    if key.kind == KeyEventKind::Press
                        && draft.attachments.len()
                            > draft.pending.as_ref().map_or(0, |p| p.attachment_count)
                    {
                        draft.attachments.pop();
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
                        if self.active_endpoint_id.is_local() {
                            if key.code == KeyCode::PageUp
                                && draft.scroll_from_bottom == hit.max_scroll
                            {
                                draft.history.earlier(&target.binding);
                            } else if key.code == KeyCode::PageDown && draft.scroll_from_bottom == 0
                            {
                                draft.history = Default::default();
                            }
                        }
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
        if id.starts_with("control:") {
            self.chat_control(
                target,
                ChatControlAction::Choose {
                    id: id.to_owned(),
                    index: option,
                },
                outcome,
            );
            return;
        }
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
        picker.selected = Some(option);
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
                || (request.request_id == 0 && p.attachment_count == 0 && p.text == request.text)
        });
        if !matched {
            return false;
        }
        let pending = draft.pending.take().expect("matched pending request");
        if let Some(reason) = error {
            self.set_endpoint_error(reason);
        } else {
            draft.history = Default::default();
            draft.attachments.drain(..pending.attachment_count);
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
        let control = hit
            .controls
            .iter()
            .find(|(rect, _)| contains(*rect, point))
            .map(|(_, kind)| *kind);
        let draft = self.chat.drafts.entry(target.clone()).or_default();
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if contains(hit.attach_rect, point) {
                    draft
                        .attachment_path
                        .get_or_insert_with(TextEditor::default);
                }
                self.chat.focused = Some(target.clone());
                self.selection = None;
                if self.focused_pane_id().as_ref() != Some(&target.pane_id) {
                    self.push_endpoint_method(
                        crate::api::schema::Method::PaneFocus(crate::api::schema::PaneTarget {
                            pane_id: target.pane_id.clone(),
                        }),
                        outcome,
                    );
                }
                if let Some(kind) = control {
                    self.chat_control(&target, ChatControlAction::Open(kind), outcome);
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
                    if self.active_endpoint_id.is_local() {
                        if amount < 0 && draft.scroll_from_bottom == hit.max_scroll {
                            draft.history.earlier(&target.binding);
                        } else if amount > 0 && draft.scroll_from_bottom == 0 {
                            draft.history = Default::default();
                        }
                    }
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
                    supports_file_input: chat.supports_file_input,
                    thinking: chat.thinking,
                    reading_history: self
                        .chat
                        .drafts
                        .get(&hit.target)
                        .is_some_and(|d| d.history.reading()),
                    history_error: self
                        .chat
                        .drafts
                        .get(&hit.target)
                        .and_then(|d| d.history.error.clone()),
                    messages: self
                        .chat
                        .drafts
                        .get(&hit.target)
                        .map_or(chat.messages.as_slice(), |draft| {
                            draft.history.rows(&chat.messages)
                        })
                        .to_vec(),
                    controls: self
                        .chat
                        .drafts
                        .get(&hit.target)
                        .and_then(|draft| draft.controls.bar(chat)),
                    question: self
                        .chat
                        .drafts
                        .get(&hit.target)
                        .and_then(|draft| draft.controls.question(chat))
                        .or_else(|| chat.question.clone()),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod history_viewport_tests {
    use super::*;

    #[test]
    fn viewport_after_65535_rows_shows_the_expected_lines() {
        let mut lines = vec![Line::raw("x"); usize::from(u16::MAX) + 2];
        lines.push(Line::raw("old"));
        lines.push(Line::raw("new"));
        let body = Rect::new(0, 0, 8, 2);
        let (view, height, top) = history_viewport(lines, body, 0);
        let mut buffer = Buffer::empty(body);
        view.render(body, &mut buffer);
        assert_eq!(top, height - 2);
        assert_eq!(buffer[(0, 0)].symbol(), "o");
        assert_eq!(buffer[(0, 1)].symbol(), "n");
    }
}
