//! Match a pending rollout request to Codex's current native question picker.
//! Its numbered shortcuts submit directly, including on the last question.
use super::PaneRuntime;
use crate::codex_transcript::{ChatOption, ChatQuestion};
use crate::ghostty::{CellStyle, CellWide, Terminal};
use crate::protocol::CodexChatAnswer;

pub(super) struct Row {
    pub(super) text: String,
    pub(super) highlighted: String,
    pub(super) first_style: CellStyle,
    pub(super) indent: Option<u16>,
}

impl Row {
    pub(super) fn read(terminal: &Terminal, y: usize) -> Option<Self> {
        let mut text = String::new();
        let mut first_style = None;
        let mut highlighted = String::new();
        let mut indent = None;
        terminal
            .visit_styled_screen_row(y.try_into().ok()?, |x, wide, points, style| {
                if matches!(wide, CellWide::SpacerHead | CellWide::SpacerTail) {
                    return;
                }
                if points.is_empty() {
                    text.push(' ');
                } else {
                    for c in points.iter().filter_map(|c| char::from_u32(*c)) {
                        if !c.is_whitespace() {
                            first_style.get_or_insert(style);
                            indent.get_or_insert(x);
                        }
                        if style.bg_color.is_some() || style.inverse {
                            highlighted.push(c);
                        }
                        text.push(c);
                    }
                }
            })
            .ok()?;
        Some(Self {
            text: text.trim().to_owned(),
            first_style: first_style.unwrap_or_default(),
            highlighted,
            indent,
        })
    }

    fn option(&self) -> Option<(usize, &str)> {
        let line = if self.indent == Some(2) {
            self.text.strip_prefix("› ")?
        } else if self.indent == Some(4) {
            &self.text
        } else {
            return None;
        };
        let (number, label) = line.split_once(". ")?;
        let index = number.parse::<usize>().ok()?.checked_sub(1)?;
        Some((index, label))
    }
}

pub(super) fn compact(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_whitespace()).collect()
}

pub(crate) fn matches_label(text: &str, label: &str) -> bool {
    let visible = text
        .split("  ")
        .next()
        .unwrap_or(text)
        .trim_end_matches('…');
    text.starts_with(label) || (!visible.is_empty() && label.starts_with(visible))
}

fn picker(terminal: &Terminal, questions: &[ChatQuestion]) -> Option<ChatQuestion> {
    if questions.is_empty()
        || terminal
            .mode_get(crate::ghostty::MODE_SYNCHRONIZED_OUTPUT)
            .ok()?
    {
        return None;
    }
    let start = terminal.scrollback_rows().ok()?;
    let height = usize::from(terminal.rows().ok()?);
    let rows = (start..start + height)
        .map(|y| Row::read(terminal, y))
        .collect::<Option<Vec<_>>>()?;
    let (header, marker) = rows
        .iter()
        .enumerate()
        .rev()
        .find(|(_, row)| row.first_style.faint && row.text.starts_with("Question "))?;
    let counter = marker
        .text
        .strip_prefix("Question ")?
        .split_whitespace()
        .next()?;
    let (page, total) = counter.split_once('/')?;
    if total.parse::<usize>().ok()? != questions.len() {
        return None;
    }
    let mut question = questions
        .get(page.parse::<usize>().ok()?.checked_sub(1)?)?
        .clone();
    let body = &rows[header + 1..];
    // Focused notes also show the old selected row. Only the choices footer
    // accepts number keys. In notes those same bytes would edit the draft.
    let last = body.iter().rposition(|row| row.option().is_some())?;
    let footer: String = body[last + 1..]
        .iter()
        .map(|row| compact(&row.text))
        .collect();
    if !(footer.contains("tabtoaddnotes") || footer.contains("tabtoeditnotes"))
        || !footer.contains("entertosubmit")
        || !footer.ends_with("esctointerrupt")
    {
        return None;
    }
    let first = body.iter().position(|row| row.option().is_some())?;
    let title: String = body[..first].iter().map(|row| compact(&row.text)).collect();
    if title != compact(&question.question) {
        return None;
    }
    let viewport = terminal.scrollbar().ok()?;
    let mut selected = false;
    let supplied = question.options.len();
    for (y, row) in body.iter().enumerate().skip(first) {
        let Some((index, text)) = row.option() else {
            continue;
        };
        let screen_y = start + header + 1 + y;
        let visible_y = screen_y
            .checked_sub(viewport.offset)
            .filter(|y| *y < viewport.len)
            .and_then(|y| y.try_into().ok());
        if index == supplied && matches_label(text, "None of the above") {
            question.options.push(ChatOption {
                label: "None of the above".into(),
                description: "可在左侧按 Tab 添加备注。".into(),
                row: visible_y,
            });
        } else {
            let option = question.options.get_mut(index)?;
            if !matches_label(text, &option.label) {
                return None;
            }
            option.row = visible_y;
        }
        selected |= row.text.starts_with("› ") && row.first_style.bold && row.first_style.inverse;
    }
    selected.then_some(question)
}

impl PaneRuntime {
    pub(super) fn codex_question(&self, questions: &[ChatQuestion]) -> Option<ChatQuestion> {
        if questions.is_empty() {
            return None;
        }
        let core = self.terminal.ghostty.core.lock().ok()?;
        picker(&core.terminal, questions)
    }

    pub(super) fn chat_question(
        &self,
        provider: crate::codex_transcript::ChatProvider,
        questions: &[ChatQuestion],
    ) -> Option<ChatQuestion> {
        match provider {
            crate::codex_transcript::ChatProvider::Antigravity => {
                self.agy_picker(questions).map(|p| p.question)
            }
            crate::codex_transcript::ChatProvider::Codex => self.codex_question(questions),
            crate::codex_transcript::ChatProvider::Claude => {
                self.claude_picker(questions).map(|p| p.question)
            }
        }
    }

    pub(crate) fn answer_codex_question(
        &self,
        binding: &str,
        answer: &CodexChatAnswer,
    ) -> Result<(), String> {
        let stale = || "这个问题已切换或结束，请查看当前选项。".to_owned();
        let _output = self.content_write_lock.lock().map_err(|_| stale())?;
        let revision = self.content_seq();
        if self
            .last_composer_input
            .get()
            .is_some_and(|input| !input.question_shortcut && input.may_be_pending(revision))
        {
            return Err("终端正在处理输入，请稍后重试。".into());
        }
        let (chat, _, questions) = self.codex_chat.snapshot().ok_or_else(stale)?;
        let (question, bytes) = match chat.provider {
            crate::codex_transcript::ChatProvider::Antigravity => {
                let picker = self.agy_picker(&questions).ok_or_else(stale)?;
                let bytes = picker.answer_bytes(answer).ok_or_else(stale)?;
                (picker.question, bytes)
            }
            crate::codex_transcript::ChatProvider::Claude => {
                let picker = self.claude_picker(&questions).ok_or_else(stale)?;
                let bytes = picker.answer_bytes(answer).ok_or_else(stale)?;
                (picker.question, bytes)
            }
            crate::codex_transcript::ChatProvider::Codex => {
                let question = self.codex_question(&questions).ok_or_else(stale)?;
                if answer.custom_text.is_some()
                    || question.options.get(answer.option).is_none()
                    || answer.option >= 9
                {
                    return Err(stale());
                }
                (question, vec![b'1' + answer.option as u8])
            }
        };
        let question = self
            .codex_chat
            .present_question(binding, question)
            .ok_or_else(stale)?;
        if question.id != answer.question_id {
            return Err(stale());
        }
        // Reserve this question before queueing to prevent duplicate clicks,
        // even if a redraw happens before Codex handles the first digit.
        if !self
            .codex_chat
            .set_question_submitted(binding, &question.id, true)
        {
            return Err(stale());
        }
        if self.try_send_bytes(bytes::Bytes::from(bytes)).is_err() {
            self.codex_chat
                .set_question_submitted(binding, &question.id, false);
            return Err("终端输入队列暂不可用，请重试。".into());
        }
        // Re-reading the picker and reserving its presentation protects a
        // question shortcut. A click on the newly visible next question can
        // therefore be accepted immediately, even within the native-key guard.
        if let Some(mut input) = self.last_composer_input.get() {
            input.question_shortcut = true;
            self.last_composer_input.set(Some(input));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(id: &str, title: &str) -> ChatQuestion {
        ChatQuestion {
            id: id.to_owned(),
            header: "颜色".into(),
            question: title.into(),
            options: ["蓝色", "绿色"]
                .map(|s| ChatOption {
                    label: s.into(),
                    description: String::new(),
                    row: None,
                })
                .into(),
            ..Default::default()
        }
    }

    const OPTIONS: &str = "  \x1b[1;7m› 1. 蓝色       \x1b[0m\r\n    2. 绿色      预览\r\n    3. None of the above  Optionally, add details in notes (tab)";
    const FOOTER: &str = "  tab to add notes | enter to submit all\r\n  ←/→ to navigate questions | esc to interrupt";
    fn screen(title: &str, options: &str, footer: &str) -> PaneRuntime {
        let screen = format!("  \x1b[2mQuestion 2/2 (1 unanswered)\x1b[0m\r\n  {title}\r\n\r\n{options}\r\n\r\n{footer}");
        PaneRuntime::test_with_screen_bytes(80, 12, screen.as_bytes())
    }

    #[tokio::test]
    async fn codex_question_matches_current_page_wrapped_title_and_native_other() {
        let questions = vec![
            question("call:0", "初始问题？"),
            question("call:1", "1. 请选择一个颜色？"),
        ];
        let runtime = screen("1. 请选择\r\n  一个颜色？", OPTIONS, FOOTER);
        let active = runtime.codex_question(&questions).unwrap();
        assert_eq!(active.id, "call:1");
        assert_eq!(active.options.len(), 3);
        assert_eq!(active.options[0].row, Some(4));
        assert_eq!(active.options[1].row, Some(5));
        assert_eq!(active.options[2].label, "None of the above");
        assert_eq!(active.options[2].row, Some(6));
    }

    #[tokio::test]
    async fn codex_question_keeps_picker_when_native_other_label_wraps_beside_its_description() {
        let questions = vec![question("call:0", "A"), question("call:1", "B")];
        let options = "  \x1b[1;7m› 1. 蓝色\x1b[0m\r\n    2. 绿色\r\n    3. None of the    Optionall\r\n       above          y, add";
        let active = screen("B", options, FOOTER)
            .codex_question(&questions)
            .unwrap();
        assert_eq!(active.options[2].label, "None of the above");
        assert_eq!(active.options[2].row, Some(5));
    }

    #[tokio::test]
    async fn codex_question_rejects_notes_stale_prompt_and_plain_transcript_text() {
        let questions = vec![question("call:0", "A"), question("call:1", "请选择？")];
        for (title, rows, footer) in [
            ("另一个问题？", OPTIONS, FOOTER),
            (
                "请选择？",
                OPTIONS,
                "  tab or esc to clear notes | enter to submit answer",
            ),
            ("请选择？", OPTIONS, "  › Ask Codex to do anything"),
            ("请选择？", "  › 1. 蓝色\r\n    2. 绿色", FOOTER),
            ("请选择？", "  \x1b[1;7m› 1. 红色\x1b[0m", FOOTER),
        ] {
            assert!(screen(title, rows, footer)
                .codex_question(&questions)
                .is_none());
        }
        assert!(screen("请选择？", OPTIONS, FOOTER)
            .codex_question(&questions[..1])
            .is_none());
    }
}
