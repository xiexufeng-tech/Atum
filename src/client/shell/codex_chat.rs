use super::*;
use crate::codex_transcript::{ChatRole, CodexChat};
use crossterm::event::{KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Paragraph, Widget, Wrap};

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
    max_scroll: usize,
    picker: Option<PickerHit>,
}

struct Draft {
    pending: Option<String>,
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
            scroll_from_bottom: 0,
            picker: None,
        }
    }
}

#[derive(Default)]
pub(super) struct ChatState {
    pub(super) focused: Option<ChatTarget>,
    drafts: HashMap<ChatTarget, Draft>,
    pub(super) capture_answer_click: bool,
}

impl ChatState {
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

fn history<'a>(chat: &'a CodexChat, palette: &Palette) -> Paragraph<'a> {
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
        lines.extend(message.text.split('\n').map(Line::raw));
    }
    Paragraph::new(lines).wrap(Wrap { trim: false })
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
        let content = history(chat, palette);
        let max_scroll = content
            .line_count(width)
            .saturating_sub(usize::from(body.height));
        draft.scroll_from_bottom = draft.scroll_from_bottom.min(max_scroll);
        let top = max_scroll - draft.scroll_from_bottom;
        content
            .scroll((u16::try_from(top).unwrap_or(u16::MAX), 0))
            .render(body, &mut buffer);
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
            max_scroll,
            picker,
        });
    }
    hits
}

impl ClientShellState {
    pub(super) fn chat_input_active(&self) -> bool {
        self.chat.focused.is_some()
            && self.mode == ClientShellMode::Terminal
            && self.overlay.is_none()
            && self.popup_terminal_id.is_none()
            && !self.popup_pending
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
            if key.kind == KeyEventKind::Press
                && self.hits.chats.iter().any(|hit| hit.target == target)
            {
                if let Some(draft) = self.chat.drafts.get_mut(&target) {
                    if draft.editor.len() > crate::protocol::MAX_CHAT_INPUT {
                        self.set_endpoint_error("Message exceeds the 64 KiB limit.");
                    } else if draft.pending.is_none() && !draft.editor.trim().is_empty() {
                        outcome.requests.push(crate::protocol::codex_chat_submit(
                            target.pane_id,
                            target.binding,
                            draft.editor.to_string(),
                        ));
                        draft.pending = Some(draft.editor.to_string());
                        draft.scroll_from_bottom = 0;
                    }
                }
            }
        } else if let Some(draft) = self.chat.drafts.get_mut(&target) {
            match key.code {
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
        pane_id: &str,
        binding: &str,
        text: &str,
        error: Option<&str>,
    ) -> bool {
        let target = ChatTarget {
            pane_id: pane_id.to_owned(),
            binding: binding.to_owned(),
        };
        let Some(draft) = self.chat.drafts.get_mut(&target) else {
            return false;
        };
        if draft.pending.as_deref() != Some(text) {
            return false;
        }
        draft.pending = None;
        if let Some(reason) = error {
            self.set_endpoint_error(reason);
        } else if draft.editor.as_str() == text {
            draft.editor.clear();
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

    pub(crate) fn desktop_chat_panels(
        &self,
        cols: u16,
        rows: u16,
    ) -> Vec<crate::client::desktop::DesktopChatPanel> {
        if self.overlay.is_some()
            || self.popup_pending
            || self.popup_terminal_id.is_some()
            || self.mode != ClientShellMode::Terminal
            || self.endpoint_error.is_some()
            || self.config_diagnostic.is_some()
            || self.copy_feedback.is_some()
            || self.endpoint_status(&self.active_endpoint_id) != Some(ClientEndpointStatus::Online)
            || self.last_composed_size != Some((cols, rows))
        {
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
                    messages: chat.messages.clone(),
                    question: chat.question.clone(),
                })
            })
            .collect()
    }
}
