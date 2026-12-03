use super::*;
use crate::protocol::CodexChatAnswer;

pub(super) struct QuestionCard {
    prompt: ChatQuestion,
    cursor: Option<usize>,
    pub(super) custom: Option<Draft>,
    scroll: ScrollHandle,
    submission: Option<Submission>,
    error: Option<String>,
}

enum Submission {
    Sending {
        answer: CodexChatAnswer,
        _timeout: gpui::Task<()>,
    },
    Accepted,
}

impl QuestionCard {
    fn new(prompt: ChatQuestion) -> Self {
        Self {
            cursor: crate::client::chat_controls::initial_option(&prompt),
            prompt,
            custom: None,
            scroll: ScrollHandle::new(),
            submission: None,
            error: None,
        }
    }

    fn finish(&mut self, answer: &CodexChatAnswer, error: Option<String>) -> bool {
        if self.prompt.id != answer.question_id
            || !matches!(&self.submission, Some(Submission::Sending { answer: pending, .. }) if pending == answer)
        {
            return false;
        }
        self.submission = error.is_none().then_some(Submission::Accepted);
        if error.is_none() {
            self.custom = None;
        }
        self.error = error;
        true
    }

    pub(super) fn ready(&self) -> bool {
        self.submission.is_none()
    }

    pub(super) fn awaiting_ack(&self) -> bool {
        matches!(self.submission, Some(Submission::Sending { .. }))
    }
}

impl Chat {
    pub(super) fn present_question(
        &mut self,
        prompt: Option<ChatQuestion>,
        cx: &mut Context<Self>,
    ) {
        if self.question.as_ref().map(|card| &card.prompt) == prompt.as_ref() {
            return;
        }
        match (&mut self.question, prompt) {
            (Some(card), Some(prompt)) if card.prompt.id == prompt.id => {
                card.cursor = card.cursor.filter(|&index| index < prompt.options.len());
                card.prompt = prompt;
            }
            (_, prompt) => {
                self.question = prompt.map(QuestionCard::new);
                self.draft.marked = None;
                self.layout = None;
                self.dragging = false;
            }
        }
        cx.notify();
    }

    pub(super) fn choose_answer(
        &mut self,
        question_id: &str,
        option: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(card) = &mut self.question else {
            return;
        };
        if card.prompt.id != question_id
            || !card.ready()
            || option >= card.prompt.options.len()
            || !crate::client::chat_option_enabled(&card.prompt, option)
        {
            return;
        }
        card.cursor = Some(option);
        if self.controls.as_ref().is_some_and(|bar| bar.prompt) {
            self.control_action(
                ChatControlAction::Choose {
                    id: question_id.to_owned(),
                    index: option,
                },
                cx,
            );
            return;
        }
        if card.prompt.custom_option == Some(option) {
            card.custom.get_or_insert_with(Draft::default);
            card.error = None;
            self.layout = None;
            self.dragging = false;
            self.focus.focus(window);
            cx.notify();
        } else {
            card.custom = None;
            self.answer(question_id, option, None, cx);
        }
    }

    pub(super) fn cancel_custom_answer(&mut self) {
        if let Some(card) = self.question.as_mut().filter(|card| card.ready()) {
            card.custom = None;
            self.layout = None;
        }
    }

    pub(super) fn submit_custom_answer(&mut self, cx: &mut Context<Self>) {
        let Some(card) = &self.question else {
            return;
        };
        let (Some(option), Some(editor)) = (card.prompt.custom_option, card.custom.as_ref()) else {
            return;
        };
        if editor.text.trim().is_empty() || editor.marked.is_some() {
            return;
        }
        let id = card.prompt.id.clone();
        let text = editor.text.clone();
        self.answer(&id, option, Some(text), cx);
    }

    fn answer(
        &mut self,
        question_id: &str,
        option: usize,
        custom_text: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(card) = &mut self.question else {
            return;
        };
        if card.prompt.id != question_id
            || option >= card.prompt.options.len()
            || card.submission.is_some()
            || self.target.binding.is_empty()
        {
            return;
        }
        let answer = CodexChatAnswer {
            question_id: question_id.to_owned(),
            option,
            custom_text,
        };
        let request = CodexChatSubmit {
            pane_id: self.target.pane_id.clone(),
            binding: self.target.binding.clone(),
            text: String::new(),
            answer: Some(answer.clone()),
            images: Vec::new(),
            request_id: 0,
        };
        card.cursor = Some(option);
        if self
            .input
            .send(ClientLoopEvent::DesktopChatSend {
                endpoint_id: self.target.endpoint_id.clone(),
                request,
            })
            .is_err()
        {
            card.error = Some("会话连接已断开。".into());
        } else {
            card.error = None;
            let timeout = cx
                .background_executor()
                .timer(std::time::Duration::from_secs(12));
            let timeout_answer = answer.clone();
            let task = cx.spawn(async move |chat, cx| {
                timeout.await;
                let _ = chat.update(cx, |chat, cx| {
                    chat.answer_result(
                        timeout_answer,
                        Some("未收到回答确认。请检查终端后再试。".into()),
                        cx,
                    );
                });
            });
            card.submission = Some(Submission::Sending {
                answer,
                _timeout: task,
            });
        }
        cx.notify();
    }

    pub(super) fn answer_result(
        &mut self,
        answer: CodexChatAnswer,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(card) = &mut self.question {
            if card.finish(&answer, error) {
                cx.notify();
            }
        }
    }

    pub(super) fn question_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(card) = &mut self.question else {
            return;
        };
        let key = &event.keystroke;
        if key.modifiers != gpui::Modifiers::default() {
            return;
        }
        let last = card.prompt.options.len().saturating_sub(1);
        match key.key.as_str() {
            "escape"
                if !event.is_held && self.controls.as_ref().is_some_and(|bar| bar.can_close) =>
            {
                self.control_action(ChatControlAction::Close, cx);
            }
            "f6" | "escape" if !event.is_held => self.terminal.focus(window),
            "up" | "down" | "home" | "end" if card.submission.is_none() => {
                card.cursor = match key.key.as_str() {
                    "up" => crate::client::chat_controls::step_option(
                        card.cursor,
                        card.prompt.options.len(),
                        -1,
                    ),
                    "down" => crate::client::chat_controls::step_option(
                        card.cursor,
                        card.prompt.options.len(),
                        1,
                    ),
                    "home" => Some(0),
                    _ => Some(last),
                };
                // The question text precedes the option rows.
                if let Some(index) = card.cursor {
                    card.scroll.scroll_to_item(index + 1);
                }
            }
            "enter" | "space"
                if !event.is_held && (key.key == "enter" || card.prompt.multi_select) =>
            {
                let id = card.prompt.id.clone();
                if let Some(option) = card.cursor {
                    self.choose_answer(&id, option, window, cx);
                }
            }
            _ => {}
        }
        window.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn question_card(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let card = self.question.as_ref().expect("rendering active question");
        let prompt = &card.prompt;
        let ready = card.submission.is_none()
            && !self.target.binding.is_empty()
            && !self.controls.as_ref().is_some_and(|bar| bar.busy);
        let focused = self.focus.is_focused(window);
        let mut list = div()
            .id("question-options")
            .track_scroll(&card.scroll)
            .overflow_y_scroll()
            .min_h_0()
            .px(px(9.))
            .child(
                div()
                    .py(px(6.))
                    .when(!prompt.header.is_empty(), |row| {
                        row.child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(0xaaaaaa))
                                .child(prompt.header.clone()),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(14.))
                            .line_height(px(20.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(prompt.question.clone()),
                    ),
            );
        for (index, option) in prompt.options.iter().enumerate() {
            let enabled = crate::client::chat_option_enabled(prompt, index);
            let selected = Some(index) == card.cursor && (focused || card.submission.is_some());
            let id = prompt.id.clone();
            list = list.child(
                div()
                    .id(gpui::ElementId::named_usize(id.clone(), index))
                    .py(px(5.))
                    .px(px(7.))
                    .mb(px(3.))
                    .rounded_sm()
                    .border_1()
                    .border_color(rgb(if selected { 0xa8a8a8 } else { 0x454545 }))
                    .bg(rgb(if selected { 0x383838 } else { 0x282828 }))
                    .child(
                        div()
                            .text_size(px(13.))
                            .when(!enabled, |row| row.text_color(rgb(0x888888)))
                            .line_height(px(18.))
                            .child(crate::client::chat_option_label(prompt, index)),
                    )
                    .when(!option.description.is_empty(), |row| {
                        row.child(
                            div()
                                .text_size(px(12.))
                                .line_height(px(17.))
                                .text_color(rgb(0xb6b6b6))
                                .child(option.description.clone()),
                        )
                    })
                    .when(ready && enabled, |button| {
                        button
                            .cursor_pointer()
                            .hover(|hover| hover.bg(rgb(0x393939)))
                            .on_click(cx.listener(move |chat, _, window, cx| {
                                chat.focus.focus(window);
                                chat.choose_answer(&id, index, window, cx);
                            }))
                    }),
            );
        }
        let status = match (&card.error, &card.submission) {
            (Some(error), _) => error.as_str(),
            _ if self.controls.as_ref().is_some_and(|bar| bar.busy) => "正在处理…",
            (_, Some(Submission::Sending { .. })) => "正在提交回答…",
            (_, Some(Submission::Accepted)) => "已提交回答",
            _ if card.custom.is_some() => "Enter 提交　Esc 取消",
            _ if focused && prompt.multi_select => "↑ ↓ 选择　空格或 Enter 确认",
            _ if focused => "↑ ↓ 选择　Enter 确认",
            _ => "点击选项回答 · F6 使用键盘",
        };
        div()
            .flex()
            .flex_col()
            .max_h(gpui::relative(0.72))
            .min_h_0()
            .border_t_1()
            .border_color(rgb(0x505050))
            .bg(rgb(0x242424))
            .child(list)
            .child(
                div()
                    .flex_none()
                    .px(px(10.))
                    .py(px(4.))
                    .text_size(px(11.))
                    .text_color(rgb(0xb0b0b0))
                    .child(status.to_owned()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn question_acknowledgement_matches_the_active_question_and_option() {
        let answer = |id: &str, option| CodexChatAnswer {
            question_id: id.to_owned(),
            option,
            custom_text: None,
        };
        let sending = || {
            Some(Submission::Sending {
                answer: answer("second", 1),
                _timeout: gpui::Task::ready(()),
            })
        };
        let mut card = QuestionCard::new(ChatQuestion {
            id: "second".into(),
            header: String::new(),
            question: "Which target?".into(),
            options: Vec::new(),
            ..Default::default()
        });
        card.submission = sending();
        assert!(!card.finish(&answer("first", 1), None));
        assert!(!card.finish(&answer("second", 0), None));
        assert!(card.awaiting_ack());
        assert!(card.finish(&answer("second", 1), Some("retry".into())));
        assert!(card.submission.is_none());
        assert_eq!(card.error.as_deref(), Some("retry"));
        card.submission = sending();
        assert!(card.finish(&answer("second", 1), None));
        assert!(matches!(card.submission, Some(Submission::Accepted)));
        assert!(!card.finish(&answer("second", 1), Some("late".into())));
        assert!(card.error.is_none());
    }
}
