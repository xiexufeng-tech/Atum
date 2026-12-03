//! Claude's native AskUserQuestion widget. Match the active tool call, styled
//! tab, title and option rows before translating a click into native input.
use super::codex_question::{compact, Row};
use super::PaneRuntime;
use crate::codex_transcript::{ChatOption, ChatQuestion};
use crate::ghostty::Terminal;
use crate::protocol::CodexChatAnswer;

pub(super) struct Picker {
    pub(super) question: ChatQuestion,
    custom_focused: bool,
}

impl Picker {
    pub(super) fn answer_bytes(&self, answer: &CodexChatAnswer) -> Option<Vec<u8>> {
        let q = &self.question;
        q.options.get(answer.option)?;
        let mut bytes = Vec::new();
        if q.custom_option == Some(answer.option) {
            let text = answer.custom_text.as_ref()?;
            if text.trim().is_empty()
                || text.len() > crate::protocol::MAX_CHAT_INPUT
                || text.chars().any(char::is_control)
            {
                return None;
            }
            if !self.custom_focused {
                bytes.push(b'1'.checked_add(u8::try_from(answer.option).ok()?)?);
            }
            bytes.extend_from_slice(b"\x1b[200~");
            bytes.extend_from_slice(text.as_bytes());
            bytes.extend_from_slice(b"\x1b[201~");
            // Typing checks the custom checkbox immediately. Enter would
            // uncheck it. Leave the editor so digit shortcuts work again.
            bytes.extend_from_slice(if q.multi_select { b"\x1b[A" } else { b"\r" });
        } else {
            if answer.custom_text.is_some() {
                return None;
            }
            // A digit entered while editing free text goes into that text.
            if self.custom_focused {
                bytes.extend_from_slice(b"\x1b[A");
            }
            if q.advance_option == Some(answer.option) {
                if q.checked.is_empty() {
                    return None;
                }
                bytes.push(b'\t');
            } else {
                bytes.push(b'1'.checked_add(u8::try_from(answer.option).ok()?)?);
            }
        }
        Some(bytes)
    }
}

fn content(text: &str) -> &str {
    text.trim().trim_start_matches('❯').trim_start()
}

fn numbered(text: &str) -> Option<(usize, Option<bool>, &str)> {
    let (num, label) = content(text).split_once(". ")?;
    let i = num.parse::<usize>().ok()?.checked_sub(1)?;
    let (checked, label) = if let Some(s) = label.strip_prefix("[✔] ") {
        (Some(true), s)
    } else if let Some(s) = label.strip_prefix("[ ] ") {
        (Some(false), s)
    } else {
        (None, label)
    };
    Some((i, checked, label))
}

pub(crate) fn row_matches(text: &str, index: usize, option: &ChatOption) -> bool {
    if matches!(content(text), "Next" | "Submit") && content(text) == option.label {
        return true;
    }
    numbered(text).is_some_and(|(i, _, label)| {
        i == index && !label.is_empty() && compact(&option.label).starts_with(&compact(label))
    })
}

fn separator(row: &Row) -> bool {
    row.indent == Some(0) && row.text.starts_with("────") && row.text.chars().all(|c| c == '─')
}

struct Screen {
    rows: Vec<Row>,
    first: usize,
    viewport: std::ops::Range<usize>,
}

impl Screen {
    fn read(terminal: &Terminal) -> Option<Self> {
        if terminal
            .mode_get(crate::ghostty::MODE_SYNCHRONIZED_OUTPUT)
            .ok()?
            || !terminal
                .mode_get(crate::ghostty::MODE_BRACKETED_PASTE)
                .ok()?
        {
            return None;
        }
        let history = terminal.scrollback_rows().ok()?;
        // Ink can place the first rows of a large widget in scrollback.
        let first = history.saturating_sub(100);
        let end = history + usize::from(terminal.rows().ok()?);
        let viewport = terminal.scrollbar().ok()?;
        let mut rows: Vec<_> = (first..end)
            .map(|y| Row::read(terminal, y))
            .collect::<Option<_>>()?;
        let last = rows.iter().rposition(|r| !r.text.is_empty())?;
        if first + last < history {
            return None;
        }
        rows.truncate(last + 1);
        Some(Self {
            rows,
            first,
            viewport: viewport.offset..viewport.offset + viewport.len,
        })
    }

    fn y(&self, i: usize) -> Option<u16> {
        let abs = self.first + i;
        self.viewport
            .contains(&abs)
            .then(|| (abs - self.viewport.start).try_into().ok())
            .flatten()
    }

    fn picker(&self, questions: &[ChatQuestion]) -> Option<Picker> {
        let last = self.rows.len().checked_sub(1)?;
        // NO_COLOR removes the active tab background and title weight. The
        // native separator, tab strip, blank row, and title still delimit the form.
        let bar = (0..last).rfind(|&i| {
            let tab = self.rows[i + 1].text.trim_start_matches('←').trim_start();
            separator(&self.rows[i]) && tab.starts_with(['☐', '☒'])
        })?;
        let gap = (bar + 2..last).find(|i| self.rows[*i].text.is_empty())?;
        let title = (gap + 1..=last).find(|i| !self.rows[*i].text.is_empty())?;
        if self.rows[title].indent != Some(0) {
            return None;
        }
        let active: String = self.rows[bar + 1..gap]
            .iter()
            .map(|r| compact(&r.highlighted))
            .collect();
        if (active.is_empty() || active == "✔Submit")
            && self.rows[title].text == "Review your answers"
        {
            return self.review(questions, title);
        }
        let start = (title + 1..=last).find(|i| self.is_choice(*i))?;
        let visible_title: String = self.rows[title..start]
            .iter()
            .map(|r| compact(&r.text))
            .collect();
        let mut candidates = questions.iter().filter(|q| {
            let header: String = active.chars().skip(1).collect();
            let full = compact(&q.header);
            let matched = match header.strip_suffix('…') {
                Some(prefix) => full.starts_with(prefix),
                None => header == full,
            };
            (active.is_empty() || matched) && visible_title == compact(&q.question)
        });
        let mut q = candidates.next()?.clone();
        if candidates.next().is_some() || q.options.is_empty() || q.options.len() > 8 {
            return None;
        }
        let divider = (start..=last).find(|i| separator(&self.rows[*i]))?;
        let footer: String = self.rows[divider + 1..]
            .iter()
            .map(|r| compact(&r.text))
            .collect();
        if !footer.contains("Chataboutthis")
            || !footer.contains("Entertoselect")
            || !footer.ends_with("Esctocancel")
        {
            return None;
        }
        let mut choices: Vec<usize> = (start..divider).filter(|i| self.is_choice(*i)).collect();
        let custom = q.options.len();
        if choices.len() != custom + 1 {
            return None;
        }
        let custom_y = choices.pop()?;
        for (i, y) in choices.into_iter().enumerate() {
            let (number, checked, label) = numbered(&self.rows[y].text)?;
            if number != i
                || checked.is_some() != q.multi_select
                || label.is_empty()
                || !compact(&q.options[i].label).starts_with(&compact(label))
            {
                return None;
            }
            q.options[i].row = self.y(y);
            if checked == Some(true) {
                q.checked.push(i)
            }
        }
        let (number, checked, label) = numbered(&self.rows[custom_y].text)?;
        if number != custom || checked.is_some() != q.multi_select {
            return None;
        }
        let advance = if q.multi_select {
            Some((custom_y + 1..divider).rfind(|i| {
                matches!(content(&self.rows[*i].text), "Submit" | "Next")
                    && (self.rows[*i].indent == Some(5) || self.rows[*i].text.starts_with('❯'))
            })?)
        } else {
            None
        };
        // A custom answer may wrap. Keep it as an ordinary selectable native
        // value once entered, including when the operator typed it on the left.
        let mut custom_label = label.to_owned();
        for row in &self.rows[custom_y + 1..advance.unwrap_or(divider)] {
            if !row.text.is_empty() {
                custom_label.push_str(&row.text);
            }
        }
        let placeholder = if q.multi_select {
            "Type something"
        } else {
            "Type something."
        };
        if custom_label == placeholder {
            q.custom_option = Some(custom)
        }
        if checked == Some(true) {
            q.checked.push(custom)
        }
        q.options.push(ChatOption {
            label: custom_label,
            description: String::new(),
            row: self.y(custom_y),
        });
        if let Some(y) = advance {
            q.advance_option = Some(q.options.len());
            q.options.push(ChatOption {
                label: content(&self.rows[y].text).into(),
                description: String::new(),
                row: self.y(y),
            });
        }
        let focus = (start..divider)
            .filter(|i| self.rows[*i].text.starts_with('❯') && self.rows[*i].indent == Some(0))
            .collect::<Vec<_>>();
        if focus.len() != 1 {
            return None;
        }
        let custom_focused = focus[0] == custom_y;
        Some(Picker {
            question: q,
            custom_focused,
        })
    }

    fn is_choice(&self, y: usize) -> bool {
        let row = &self.rows[y];
        ((row.indent == Some(0) && row.text.starts_with('❯')) || row.indent == Some(2))
            && numbered(&row.text).is_some()
    }

    fn review(&self, questions: &[ChatQuestion], title: usize) -> Option<Picker> {
        if self.rows[title].text != "Review your answers" {
            return None;
        }
        let last = self.rows.len().checked_sub(1)?;
        let first = last.checked_sub(1)?;
        if numbered(&self.rows[first].text)? != (0, None, "Submit answers")
            || numbered(&self.rows[last].text)? != (1, None, "Cancel")
            || !self.rows[first..]
                .iter()
                .any(|r| r.text.starts_with('❯') && r.indent == Some(0))
        {
            return None;
        }
        let summary: Vec<_> = self.rows[title + 1..first]
            .iter()
            .map(|r| r.text.as_str())
            .filter(|s| !s.is_empty())
            .collect();
        if summary.last() != Some(&"Ready to submit your answers?") {
            return None;
        }
        let q = ChatQuestion {
            id: questions.first()?.id.clone(),
            header: "Review your answers".into(),
            question: summary.join("\n"),
            options: [("Submit answers", first), ("Cancel", last)]
                .into_iter()
                .map(|(label, y)| ChatOption {
                    label: label.into(),
                    description: String::new(),
                    row: self.y(y),
                })
                .collect(),
            ..Default::default()
        };
        Some(Picker {
            question: q,
            custom_focused: false,
        })
    }
}

impl PaneRuntime {
    pub(super) fn claude_picker(&self, questions: &[ChatQuestion]) -> Option<Picker> {
        if questions.is_empty() {
            return None;
        }
        let core = self.terminal.ghostty.core.lock().ok()?;
        Screen::read(&core.terminal)?.picker(questions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(multi_select: bool) -> ChatQuestion {
        let (header, title, labels) = if multi_select {
            (
                "Platforms",
                "Which platforms should we support?",
                ["Mobile", "Desktop"],
            )
        } else {
            ("Color", "Which color should we use?", ["Blue", "Green"])
        };
        ChatQuestion {
            id: format!("tool:{header}"),
            header: header.into(),
            question: title.into(),
            multi_select,
            options: labels
                .into_iter()
                .map(|label| ChatOption {
                    label: label.into(),
                    description: String::new(),
                    row: None,
                })
                .collect(),
            ..Default::default()
        }
    }

    fn answer(option: usize, text: Option<&str>) -> CodexChatAnswer {
        CodexChatAnswer {
            question_id: "active".into(),
            option,
            custom_text: text.map(String::from),
        }
    }

    // Claude Code 2.1.326, with the native highlighted tab and wrapped footer.
    const NARROW: &str = "\x1b[?2004h──────────────────────────────\r\n←  \x1b[44m☒ Pla…\x1b[0m  ☐ Col…  ✔ Submit  →\r\n\r\n\x1b[1mWhich platforms should we\r\nsupport?\x1b[0m\r\n\r\n❯ 1. [✔] Mobile\r\n         Mobile clients\r\n  2. [ ] Desktop\r\n         Desktop clients\r\n  3. [ ] Type something\r\n     \x1b[1mNext\x1b[0m\r\n──────────────────────────────\r\n  4. Chat about this\r\n\r\nEnter to select · Tab/Arrow\r\nkeys to navigate · Esc to\r\ncancel";

    #[tokio::test]
    async fn monochrome_native_picker_accepts_the_bound_question_only() {
        let plain = NARROW
            .replace("\x1b[44m", "")
            .replace("\x1b[1m", "")
            .replace("\x1b[0m", "");
        let runtime = PaneRuntime::test_with_screen_bytes(30, 24, plain.as_bytes());
        let picker = runtime
            .claude_picker(&[question(true), question(false)])
            .unwrap();
        assert_eq!(picker.question.checked, [0]);
        assert_eq!(picker.answer_bytes(&answer(3, None)).unwrap(), b"\t");
        assert!(runtime.claude_picker(&[question(false)]).is_none());
    }

    #[tokio::test]
    async fn narrow_group_matches_truncated_tab_and_advances_from_first_multi_select() {
        let runtime = PaneRuntime::test_with_screen_bytes(30, 24, NARROW.as_bytes());
        let picker = runtime
            .claude_picker(&[question(true), question(false)])
            .unwrap();
        let q = &picker.question;
        assert_eq!(q.checked, [0]);
        assert_eq!(q.custom_option, Some(2));
        assert_eq!(q.advance_option, Some(3));
        assert_eq!(q.options[0].row, Some(6));
        assert_eq!(q.options[3].label, "Next");
        assert_eq!(picker.answer_bytes(&answer(1, None)).unwrap(), b"2");
        assert_eq!(
            picker.answer_bytes(&answer(2, Some("平板"))).unwrap(),
            "3\x1b[200~平板\x1b[201~\x1b[A".as_bytes()
        );
        assert_eq!(picker.answer_bytes(&answer(3, None)).unwrap(), b"\t");
        assert!(picker.answer_bytes(&answer(2, Some("x\x1b"))).is_none());
        assert!(runtime.claude_picker(&[question(false)]).is_none());
    }

    #[tokio::test]
    async fn single_multi_select_uses_native_submit_then_review() {
        let fixture = NARROW
            .replace("Pla…", "Platforms")
            .replace("  ☐ Col…", "")
            .replace("Next", "Submit")
            .replace("Tab/Arrow\r\nkeys", "↑/↓");
        let runtime = PaneRuntime::test_with_screen_bytes(80, 24, fixture.as_bytes());
        let picker = runtime.claude_picker(&[question(true)]).unwrap();
        assert_eq!(picker.question.options[3].label, "Submit");
        assert_eq!(picker.answer_bytes(&answer(3, None)).unwrap(), b"\t");

        let review = "\x1b[?2004h─────────────\r\n←  ☒ Platforms  \x1b[44m✔ Submit\x1b[0m  →\r\n\r\n\x1b[1mReview your answers\x1b[0m\r\n\r\n ● Which platforms should we support?\r\n   → Mobile\r\n\r\nReady to submit your answers?\r\n\r\n❯ 1. Submit answers\r\n  2. Cancel";
        let runtime = PaneRuntime::test_with_screen_bytes(80, 24, review.as_bytes());
        let picker = runtime.claude_picker(&[question(true)]).unwrap();
        assert!(picker.question.question.contains("→ Mobile"));
        assert_eq!(picker.answer_bytes(&answer(0, None)).unwrap(), b"1");
    }
}
