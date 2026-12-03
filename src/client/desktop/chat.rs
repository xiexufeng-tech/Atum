mod attachments;
mod controls;
mod draft;
mod question;

use super::{ClientLoopEvent, CELL_HEIGHT, CELL_WIDTH};
use crate::api::schema::AgentControlKind;
use crate::client::chat_controls::{ChatControlAction, ControlBar};
use crate::client::endpoint::ClientEndpointId;
use crate::client::{CHAT_THINKING_FRAMES, CHAT_THINKING_INTERVAL};
use crate::codex_transcript::{ChatMessage, ChatProvider, ChatQuestion, ChatRole};
use crate::protocol::{CodexChatResult, CodexChatSubmit};
use attachments::{Attachments, MessageRow};
use draft::Draft;
use gpui::{
    canvas, div, fill, point, prelude::*, px, rgb, size, App, Bounds, ClipboardItem, Context,
    ElementInputHandler, Entity, EntityInputHandler, FocusHandle, HighlightStyle, KeyDownEvent,
    MouseButton, Pixels, Point, Render, ScrollHandle, StyledText, TextLayout, UTF16Selection,
    UnderlineStyle, Window,
};
use question::QuestionCard;
use ratatui::layout::Rect;
use std::collections::HashMap;
use std::ops::Range;
use tokio::sync::mpsc;

#[derive(Debug)]
pub(crate) struct DesktopChatPanel {
    pub(crate) pane_id: String,
    pub(crate) binding: String,
    pub(crate) endpoint_id: ClientEndpointId,
    pub(crate) rect: Rect,
    pub(crate) focused: bool,
    pub(crate) provider: ChatProvider,
    pub(crate) supports_image_input: bool,
    pub(crate) supports_file_input: bool,
    pub(crate) messages: Vec<ChatMessage>,
    pub(crate) reading_history: bool,
    pub(crate) history_error: Option<String>,
    pub(crate) thinking: bool,
    pub(crate) question: Option<ChatQuestion>,
    pub(crate) controls: Option<ControlBar>,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(super) struct Target {
    pub(super) endpoint_id: ClientEndpointId,
    pub(super) pane_id: String,
    pub(super) binding: String,
}

#[derive(Default)]
pub(super) struct Panels {
    visible: Vec<(Target, Rect)>,
    focused_pane: Option<Target>,
    editors: HashMap<Target, Entity<Chat>>,
}

impl Panels {
    pub(super) fn present(
        &mut self,
        panels: Vec<DesktopChatPanel>,
        input: &mpsc::UnboundedSender<ClientLoopEvent>,
        terminal: &FocusHandle,
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut visible = Vec::with_capacity(panels.len());
        let previous_focus = self.focused_pane.take();
        for p in panels {
            let key = Target {
                endpoint_id: p.endpoint_id,
                pane_id: p.pane_id,
                binding: p.binding,
            };
            if p.focused {
                self.focused_pane = Some(key.clone());
            }
            let view = self.editors.entry(key.clone()).or_insert_with(|| {
                cx.new(|cx| {
                    Chat::new(
                        key.clone(),
                        p.provider,
                        input.clone(),
                        terminal.clone(),
                        window,
                        cx,
                    )
                })
            });
            view.update(cx, |chat, cx| {
                chat.provider = p.provider;
                chat.supports_image_input = p.supports_image_input;
                chat.supports_file_input = p.supports_file_input;
                if chat.controls != p.controls {
                    chat.controls = p.controls;
                    cx.notify();
                }
                chat.present_question(p.question, cx);
                if chat.history_error != p.history_error
                    || chat.reading_history != p.reading_history
                {
                    chat.history_error = p.history_error;
                    chat.reading_history = p.reading_history;
                    cx.notify();
                }
                let messages_changed = chat.messages.iter().map(|row| &row.message).ne(&p.messages);
                if messages_changed || chat.thinking != p.thinking {
                    let at_bottom =
                        chat.history.max_offset().height + chat.history.offset().y <= px(2.);
                    if messages_changed {
                        if p.reading_history && !chat.messages.is_empty() {
                            // Earlier pages are prepended. Keep the same message and pixel
                            // offset under the reader, including for variable-height images.
                            let (index, offset) = chat.history.logical_scroll_top();
                            let added = p.messages.len().saturating_sub(chat.messages.len());
                            chat.history_anchor = Some((index + added, offset));
                        }
                        chat.messages =
                            MessageRow::update(std::mem::take(&mut chat.messages), p.messages, cx);
                    }
                    chat.thinking = p.thinking;
                    if at_bottom && !p.reading_history {
                        chat.history.scroll_to_bottom();
                    }
                    cx.notify();
                }
            });
            visible.push((key, p.rect));
        }
        if previous_focus != self.focused_pane {
            if let Some(editor) = previous_focus
                .as_ref()
                .and_then(|key| self.editors.get(key))
            {
                if editor.read(cx).focus.is_focused(window) {
                    terminal.focus(window);
                }
            }
        }
        // A menu, tab switch or disconnect may remove a focused editor.
        for (key, _) in &self.visible {
            if !visible.iter().any(|(other, _)| key == other) {
                let view = &self.editors[key];
                if view.read(cx).focus.is_focused(window) {
                    terminal.focus(window);
                }
                view.update(cx, |chat, _| {
                    chat.active_draft_mut().marked = None;
                    chat.layout = None;
                    chat.messages.clear();
                });
            }
        }
        self.editors.retain(|key, view| {
            visible.iter().any(|(other, _)| key == other)
                || !view.read(cx).draft.text.is_empty()
                || !view.read(cx).attachments.items.is_empty()
                || view.read(cx).attachments.loading
                || view.read(cx).pending.is_some()
                || view
                    .read(cx)
                    .question
                    .as_ref()
                    .is_some_and(|card| card.awaiting_ack() || card.custom.is_some())
        });
        self.visible = visible;
    }

    pub(super) fn focus_chat(&self, window: &mut Window, cx: &App) -> bool {
        if let Some(view) = self
            .focused_pane
            .as_ref()
            .and_then(|key| self.editors.get(key))
        {
            view.read(cx).focus.focus(window);
            true
        } else {
            false
        }
    }

    pub(super) fn choose_option(
        &self,
        target: &Target,
        question_id: &str,
        option: usize,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.visible.iter().any(|(visible, _)| visible == target) {
            self.editors[target].update(cx, |chat, cx| {
                chat.choose_answer(question_id, option, window, cx);
            });
        }
    }

    pub(super) fn submit_result(
        &self,
        endpoint_id: ClientEndpointId,
        result: CodexChatResult,
        cx: &mut App,
    ) {
        let CodexChatResult { request, error } = result;
        let key = Target {
            endpoint_id,
            pane_id: request.pane_id,
            binding: request.binding,
        };
        if let Some(view) = self.editors.get(&key) {
            view.update(cx, |chat, cx| {
                if let Some(answer) = request.answer {
                    chat.answer_result(answer, error, cx);
                    return;
                }
                if chat.pending.as_ref().is_some_and(|pending| {
                    pending.id == request.request_id && pending.text == request.text
                }) {
                    chat.pending = None;
                    if error.is_none() {
                        chat.attachments.clear();
                        if chat.draft.text == request.text && chat.draft.marked.is_none() {
                            chat.draft = Draft::default();
                        }
                        if chat.reading_history {
                            let _ = chat.input.send(ClientLoopEvent::DesktopChatControl {
                                endpoint_id: chat.target.endpoint_id.clone(),
                                pane_id: chat.target.pane_id.clone(),
                                binding: chat.target.binding.clone(),
                                action: ChatControlAction::LiveMessages,
                            });
                        }
                        chat.history.scroll_to_bottom();
                    }
                    chat.error = error;
                    cx.notify();
                }
            });
        }
    }

    pub(super) fn elements(&self) -> impl Iterator<Item = gpui::Div> + '_ {
        self.visible.iter().map(|(key, rect)| {
            div()
                .absolute()
                .left(px(f32::from(rect.x) * CELL_WIDTH))
                .top(px(f32::from(rect.y) * CELL_HEIGHT))
                .w(px(f32::from(rect.width) * CELL_WIDTH))
                .h(px(f32::from(rect.height) * CELL_HEIGHT))
                .overflow_hidden()
                .occlude()
                .child(self.editors[key].clone())
        })
    }
}

struct PendingMessage {
    id: u64,
    text: String,
    _timeout: gpui::Task<()>,
}

struct ThinkingIndicator {
    frame: usize,
    _timer: gpui::Task<()>,
}

impl ThinkingIndicator {
    fn element(window: &mut Window, cx: &mut App) -> Entity<Self> {
        // GPUI drops the element state and its timer when the indicator leaves the view.
        window.with_global_id("thinking-indicator".into(), |id, window| {
            window.with_element_state(id, |indicator: Option<Entity<Self>>, _| {
                let indicator = indicator.unwrap_or_else(|| cx.new(Self::new));
                (indicator.clone(), indicator)
            })
        })
    }

    fn new(cx: &mut Context<Self>) -> Self {
        let executor = cx.background_executor().clone();
        let timer = cx.spawn(async move |indicator, cx| loop {
            executor.timer(CHAT_THINKING_INTERVAL).await;
            if indicator
                .update(cx, |indicator, cx| {
                    indicator.frame = (indicator.frame + 1) % CHAT_THINKING_FRAMES.len();
                    cx.notify();
                })
                .is_err()
            {
                break;
            }
        });
        Self {
            frame: 0,
            _timer: timer,
        }
    }
}

impl Render for ThinkingIndicator {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .py(px(8.))
            .text_size(px(12.))
            .text_color(rgb(0xa8a8a8))
            .whitespace_nowrap()
            .child(CHAT_THINKING_FRAMES[self.frame])
    }
}

struct Chat {
    target: Target,
    supports_image_input: bool,
    supports_file_input: bool,
    provider: ChatProvider,
    focus: FocusHandle,
    terminal: FocusHandle,
    input: mpsc::UnboundedSender<ClientLoopEvent>,
    messages: Vec<MessageRow>,
    thinking: bool,
    controls: Option<ControlBar>,
    question: Option<QuestionCard>,
    history: ScrollHandle,
    history_anchor: Option<(usize, Pixels)>,
    reading_history: bool,
    history_error: Option<String>,
    composer: ScrollHandle,
    draft: Draft,
    attachments: Attachments,
    layout: Option<TextLayout>,
    dragging: bool,
    follow_caret: bool,
    pending: Option<PendingMessage>,
    error: Option<String>,
}

impl Chat {
    fn new(
        target: Target,
        provider: ChatProvider,
        input: mpsc::UnboundedSender<ClientLoopEvent>,
        terminal: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        cx.on_focus(&focus, window, |chat, _, cx| {
            let _ = chat.input.send(ClientLoopEvent::DesktopChatFocus {
                endpoint_id: chat.target.endpoint_id.clone(),
                pane_id: chat.target.pane_id.clone(),
                binding: chat.target.binding.clone(),
            });
            cx.notify();
        })
        .detach();
        cx.on_blur(&focus, window, |chat, _, cx| {
            chat.active_draft_mut().marked = None;
            chat.dragging = false;
            cx.notify();
        })
        .detach();
        Self {
            target,
            supports_image_input: false,
            supports_file_input: false,
            provider,
            focus,
            terminal,
            input,
            messages: Vec::new(),
            thinking: false,
            controls: None,
            question: None,
            history: ScrollHandle::new(),
            history_anchor: None,
            reading_history: false,
            history_error: None,
            composer: ScrollHandle::new(),
            draft: Draft::default(),
            attachments: Attachments::default(),
            layout: None,
            dragging: false,
            follow_caret: false,
            pending: None,
            error: None,
        }
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some()
            || self.controls.as_ref().is_some_and(|bar| bar.busy)
            || self.question.is_some()
            || self.target.binding.is_empty()
            || self.draft.marked.is_some()
            || self.attachments.loading
            || (self.draft.text.trim().is_empty() && self.attachments.items.is_empty())
        {
            return;
        }
        if !self.supports_image_input
            && self
                .attachments
                .items
                .iter()
                .any(|item| item.preview.is_some())
        {
            self.error = Some(crate::client::CHAT_IMAGES_UNSUPPORTED.into());
            cx.notify();
            return;
        }
        if !self.supports_file_input
            && self
                .attachments
                .items
                .iter()
                .any(|item| item.preview.is_none())
        {
            self.error = Some(crate::client::CHAT_FILES_UNSUPPORTED.into());
            cx.notify();
            return;
        }
        let request_id = if self.attachments.items.is_empty() {
            0
        } else {
            crate::protocol::next_chat_request_id()
        };
        if self
            .input
            .send(ClientLoopEvent::DesktopChatSend {
                endpoint_id: self.target.endpoint_id.clone(),
                request: CodexChatSubmit {
                    pane_id: self.target.pane_id.clone(),
                    binding: self.target.binding.clone(),
                    text: self.draft.text.clone(),
                    answer: None,
                    request_id,
                    images: self
                        .attachments
                        .items
                        .iter()
                        .map(|image| image.upload.clone())
                        .collect(),
                },
            })
            .is_ok()
        {
            self.error = None;
            let timeout_secs = if self.attachments.items.is_empty() {
                12
            } else {
                30
            };
            let timeout = cx
                .background_executor()
                .timer(std::time::Duration::from_secs(timeout_secs));
            let task = cx.spawn(async move |chat, cx| {
                timeout.await;
                let _ = chat.update(cx, |chat, cx| {
                    chat.pending = None;
                    chat.error = Some("未收到发送确认。请检查终端后再试。".into());
                    cx.notify();
                });
            });
            self.pending = Some(PendingMessage {
                id: request_id,
                text: self.draft.text.clone(),
                _timeout: task,
            });
        } else {
            self.error = Some("会话连接已断开。".into());
        }
        cx.notify();
    }

    fn active_draft(&self) -> &Draft {
        self.question
            .as_ref()
            .and_then(|card| card.custom.as_ref())
            .unwrap_or(&self.draft)
    }

    fn active_draft_mut(&mut self) -> &mut Draft {
        self.question
            .as_mut()
            .and_then(|card| card.custom.as_mut())
            .unwrap_or(&mut self.draft)
    }

    fn custom_answer_active(&self) -> bool {
        self.question
            .as_ref()
            .is_some_and(|card| card.custom.is_some())
    }

    fn replace_editor_text(&mut self, range: Option<Range<usize>>, text: &str) {
        if self.custom_answer_active() && text.chars().any(char::is_control) {
            let text: String = text
                .replace("\r\n", "\n")
                .chars()
                .filter_map(|c| match c {
                    '\n' | '\r' | '\t' => Some(' '),
                    c if c.is_control() => None,
                    c => Some(c),
                })
                .collect();
            self.active_draft_mut().replace(range, &text);
        } else {
            self.active_draft_mut().replace(range, text);
        }
    }

    fn editor_enabled(&self) -> bool {
        self.question
            .as_ref()
            .is_none_or(|card| card.custom.is_some() && card.ready())
    }

    fn submit_editor(&mut self, cx: &mut Context<Self>) {
        if self.custom_answer_active() {
            self.submit_custom_answer(cx);
        } else {
            self.submit(cx);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if key.modifiers.platform && key.key == "w" {
            window.remove_window();
            return;
        }
        if key.modifiers == gpui::Modifiers::default() {
            let kind = self
                .controls
                .as_ref()
                .and_then(|bar| match key.key.as_str() {
                    "f7" => Some(AgentControlKind::Model),
                    "f8" => Some(AgentControlKind::Permission),
                    "f9" if bar.effort_supported => Some(AgentControlKind::Effort),
                    _ => None,
                });
            if let Some(kind) = kind {
                if !event.is_held && self.active_draft().marked.is_none() {
                    self.control_action(ChatControlAction::Open(kind), cx);
                }
                window.prevent_default();
                cx.stop_propagation();
                return;
            }
        }
        if !self.editor_enabled() {
            self.question_key(event, window, cx);
            return;
        }
        if self.active_draft().marked.is_some() {
            return;
        }
        let shortcut = key.modifiers.platform || key.modifiers.control;
        let shift = key.modifiers.shift;
        match key.key.as_str() {
            "v" if shortcut => self.paste(cx),
            "a" if shortcut => {
                self.active_draft_mut().anchor = 0;
                self.active_draft_mut().cursor = self.active_draft().text.len();
            }
            "c" | "x" if shortcut => {
                let r = self.active_draft().selection();
                if !r.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        self.active_draft().text[r].to_owned(),
                    ));
                    if key.key == "x" {
                        self.active_draft_mut().replace(None, "");
                    }
                }
            }
            "left" | "right" => self
                .active_draft_mut()
                .move_horizontal(key.key == "right", shift),
            "up" | "down" => {
                if let Some(layout) = &self.layout {
                    if let Some(p) = layout.position_for_index(self.active_draft().cursor) {
                        let dy = if key.key == "down" { 1.5 } else { -0.5 };
                        let index = self.index_at(p + point(px(0.), layout.line_height() * dy));
                        self.active_draft_mut().move_to(index, shift);
                    }
                }
            }
            "home" => self.active_draft_mut().move_to(0, shift),
            "end" => {
                let end = self.active_draft().text.len();
                self.active_draft_mut().move_to(end, shift);
            }
            "backspace" | "delete" => {
                if self.active_draft().selection().is_empty() {
                    self.active_draft_mut()
                        .move_horizontal(key.key == "delete", true);
                }
                self.active_draft_mut().replace(None, "");
            }
            "enter" if shift => {
                if !self.custom_answer_active() {
                    self.draft.replace(None, "\n");
                }
            }
            "enter" => {
                if !event.is_held {
                    self.submit_editor(cx);
                }
            }
            "escape" | "f6" => {
                if !event.is_held {
                    if self.custom_answer_active() && key.key == "escape" {
                        self.cancel_custom_answer();
                    } else {
                        self.terminal.focus(window);
                    }
                }
            }
            _ => return,
        }
        self.follow_caret = true;
        window.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }

    fn index_at(&self, p: Point<Pixels>) -> usize {
        self.layout
            .as_ref()
            .map_or(self.active_draft().cursor, |layout| {
                layout
                    .index_for_position(p)
                    .unwrap_or_else(|i| i)
                    .min(self.active_draft().text.len())
            })
    }

    fn editor(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let draft = self.active_draft();
        let cursor = draft.cursor;
        let empty = draft.text.is_empty();
        let display = if empty {
            if self.custom_answer_active() {
                "输入自定义回答…"
            } else {
                "输入消息…"
            }
            .to_owned()
        } else {
            format!("{}\u{200b}", draft.text)
        };
        let selection = draft.selection();
        let highlight = if let Some(r) = &draft.marked {
            Some((
                r.clone(),
                HighlightStyle {
                    underline: Some(UnderlineStyle {
                        thickness: px(1.),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ))
        } else if !selection.is_empty() {
            Some((
                selection.clone(),
                HighlightStyle {
                    background_color: Some(rgb(0x535353).into()),
                    ..Default::default()
                },
            ))
        } else {
            None
        };
        let text = StyledText::new(display).with_highlights(highlight);
        let layout = text.layout().clone();
        self.layout = Some(layout.clone());
        let entity = cx.entity();
        let focus = self.focus.clone();
        let focused = focus.is_focused(window);
        let composer = self.composer.clone();
        let follow_caret = std::mem::take(&mut self.follow_caret);
        let overlay = canvas(
            |_, _, _| (),
            move |bounds, _, window, cx| {
                window.handle_input(&focus, ElementInputHandler::new(bounds, entity.clone()), cx);
                if focused {
                    if let Some(p) = layout.position_for_index(cursor) {
                        let height = layout.line_height();
                        if selection.is_empty() {
                            window.paint_quad(fill(
                                Bounds::new(p, size(px(1.), height)),
                                rgb(0xf0f0f0),
                            ));
                        }
                        if follow_caret {
                            let viewport = composer.bounds();
                            let delta = if p.y < viewport.top() {
                                viewport.top() - p.y
                            } else if p.y + height > viewport.bottom() {
                                viewport.bottom() - p.y - height
                            } else {
                                px(0.)
                            };
                            if delta != px(0.) {
                                let offset = composer.offset();
                                composer.set_offset(point(
                                    offset.x,
                                    (offset.y + delta).clamp(-composer.max_offset().height, px(0.)),
                                ));
                                window.on_next_frame(move |_, cx| cx.notify(entity.entity_id()));
                            }
                        }
                    }
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        div()
            .id("composer")
            .flex_1()
            .min_w_0()
            .max_h(px(82.))
            .overflow_y_scroll()
            .track_scroll(&self.composer)
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|chat, event: &gpui::MouseDownEvent, _, cx| {
                    let index = chat.index_at(event.position);
                    chat.active_draft_mut()
                        .move_to(index, event.modifiers.shift);
                    chat.dragging = true;
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|chat, event: &gpui::MouseMoveEvent, _, cx| {
                if chat.dragging && event.pressed_button == Some(MouseButton::Left) {
                    let index = chat.index_at(event.position);
                    chat.active_draft_mut().move_to(index, true);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|chat, _, _, _| chat.dragging = false),
            )
            .child(
                div()
                    .relative()
                    .min_h(px(21.))
                    .line_height(px(21.))
                    .text_size(px(14.))
                    .text_color(rgb(if empty { 0x929292 } else { 0xf0f0f0 }))
                    .child(text)
                    .child(overlay),
            )
    }
}

impl Render for Chat {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scroll = self.history.clone();
        let mut history = div()
            .when_some(self.history_anchor.take(), |div, (index, offset)| {
                div.on_children_prepainted(move |_, window, _| {
                    if let Some(item) = scroll.bounds_for_item(index) {
                        let y = scroll.bounds().top() - item.top() + offset;
                        let position = scroll.offset();
                        scroll.set_offset(point(
                            position.x,
                            y.clamp(-scroll.max_offset().height, px(0.)),
                        ));
                        window.refresh();
                    }
                })
            })
            .id("history")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.history)
            .on_scroll_wheel(cx.listener(|chat, e: &gpui::ScrollWheelEvent, _, _| {
                if !chat.target.endpoint_id.is_local() || chat.target.binding.is_empty() {
                    return;
                }
                let dy = e.delta.pixel_delta(px(CELL_HEIGHT)).y;
                let offset = chat.history.offset().y;
                let action = if dy > px(0.) && offset + dy >= px(-2.) {
                    ChatControlAction::EarlierMessages
                } else if dy < px(0.)
                    && (chat.reading_history || chat.history_error.is_some())
                    && chat.history.max_offset().height + offset + dy <= px(2.)
                {
                    ChatControlAction::LiveMessages
                } else {
                    return;
                };
                let _ = chat.input.send(ClientLoopEvent::DesktopChatControl {
                    endpoint_id: chat.target.endpoint_id.clone(),
                    pane_id: chat.target.pane_id.clone(),
                    binding: chat.target.binding.clone(),
                    action,
                });
            }))
            .px(px(12.))
            .py(px(4.));
        if self.messages.is_empty() && self.question.is_none() && !self.thinking {
            history = history.child(div().text_size(px(12.)).text_color(rgb(0x999999)).child(
                if self.target.binding.is_empty() {
                    format!("正在连接 {} 会话…", self.provider.label())
                } else {
                    "暂无消息".to_owned()
                },
            ));
        }
        for row in &self.messages {
            let message = &row.message;
            let label = match message.role {
                ChatRole::User => "你",
                ChatRole::Assistant => self.provider.label(),
                ChatRole::Activity => "终端实况",
            };
            history = history.child(
                div()
                    .py(px(8.))
                    .child(
                        div()
                            .mb(px(3.))
                            .text_size(px(11.))
                            .text_color(rgb(0xa8a8a8))
                            .child(label),
                    )
                    .when(!message.text.is_empty(), |row| {
                        row.child(
                            div()
                                .text_size(px(14.))
                                .line_height(px(21.))
                                .child(message.text.clone()),
                        )
                    })
                    .children(row.previews.iter().cloned()),
            );
        }
        if self.thinking && self.question.is_none() {
            history = history.child(ThinkingIndicator::element(window, cx));
        }
        let enabled = if self.custom_answer_active() {
            self.question.as_ref().is_some_and(|card| card.ready())
        } else {
            self.pending.is_none() && !self.attachments.loading
        } && !self.controls.as_ref().is_some_and(|bar| bar.busy)
            && !self.target.binding.is_empty()
            && (!self.active_draft().text.trim().is_empty()
                || (self.question.is_none() && !self.attachments.items.is_empty()))
            && self.active_draft().marked.is_none();
        let send = div()
            .id("send")
            .flex_none()
            .px(px(7.))
            .py(px(2.))
            .rounded_sm()
            .text_size(px(12.))
            .bg(rgb(if enabled { 0xdddddd } else { 0x333333 }))
            .text_color(rgb(if enabled { 0x151515 } else { 0x999999 }))
            .child(if self.custom_answer_active() {
                "确认"
            } else if self.pending.is_some() {
                "发送中"
            } else {
                "发送"
            })
            .when(enabled, |button| {
                button
                    .cursor_pointer()
                    .on_click(cx.listener(|chat, _, _, cx| chat.submit_editor(cx)))
            });
        div()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(rgb(0x202020))
            .border_l_1()
            .border_color(rgb(0x505050))
            .text_color(rgb(0xeaeaea))
            .track_focus(&self.focus)
            .on_drop(
                cx.listener(|chat, paths: &gpui::ExternalPaths, window, cx| {
                    cx.stop_propagation();
                    chat.focus.focus(window);
                    chat.drop_files(paths.paths().to_vec(), cx);
                }),
            )
            .on_key_down(cx.listener(Self::key_down))
            .child(
                div()
                    .flex_none()
                    .px(px(12.))
                    .py(px(5.))
                    .text_size(px(13.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .border_b_1()
                    .border_color(rgb(0x383838))
                    .child(format!("{} Chat", self.provider.label())),
            )
            .when_some(self.controls.as_ref(), |panel, bar| {
                panel.child(self.control_bar(bar, cx))
            })
            .child(history)
            .when(
                self.question.is_none() && !self.attachments.items.is_empty(),
                |panel| panel.child(self.attachment_strip(cx)),
            )
            .when_some(
                self.error
                    .clone()
                    .or_else(|| self.controls.as_ref().and_then(|bar| bar.error.clone()))
                    .or_else(|| self.history_error.clone()),
                |panel, error| {
                    panel.child(
                        div()
                            .px(px(9.))
                            .py(px(4.))
                            .text_size(px(12.))
                            .text_color(rgb(0xcfcfcf))
                            .child(error),
                    )
                },
            )
            .map(|panel| {
                let panel = if self.question.is_some() {
                    panel.child(self.question_card(window, cx))
                } else {
                    panel
                };
                if self.question.is_none() || self.custom_answer_active() {
                    panel.child(
                        div()
                            .flex_none()
                            .flex()
                            .items_end()
                            .gap(px(6.))
                            .px(px(9.))
                            .py(px(7.))
                            .border_t_1()
                            .border_color(rgb(0x444444))
                            .bg(rgb(0x282828))
                            .when(
                                self.question.is_none()
                                    && (self.supports_image_input || self.supports_file_input),
                                |composer| composer.child(self.attach_button(cx)),
                            )
                            .child(self.editor(window, cx))
                            .child(send),
                    )
                } else {
                    panel
                }
            })
    }
}

impl EntityInputHandler for Chat {
    fn text_for_range(
        &mut self,
        r: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let draft = self.active_draft();
        let r = draft.from_utf16(r);
        *actual = Some(draft.to_utf16(r.clone()));
        Some(draft.text[r].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let draft = self.active_draft();
        Some(UTF16Selection {
            range: draft.to_utf16(draft.selection()),
            reversed: draft.anchor > draft.cursor,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.active_draft()
            .marked
            .clone()
            .map(|r| self.active_draft().to_utf16(r))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.active_draft_mut().marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editor_enabled() {
            return;
        }
        self.replace_editor_text(range, text);
        self.follow_caret = true;
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editor_enabled() {
            return;
        }
        self.active_draft_mut().compose(range, text, selected);
        self.follow_caret = true;
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        r: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.layout.as_ref()?;
        let index = self.active_draft().from_utf16(r).start;
        Some(Bounds::new(
            layout.position_for_index(index).unwrap_or(bounds.origin),
            size(px(1.), layout.line_height()),
        ))
    }

    fn character_index_for_point(
        &mut self,
        p: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let i = self.index_at(p);
        Some(self.active_draft().to_utf16(i..i).start)
    }
}
