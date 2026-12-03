//! Match agy's ask_question transcript to the current terminal form.
use super::codex_question::{compact, Row};
use super::PaneRuntime;
use crate::codex_transcript::{ChatOption, ChatQuestion};
use crate::ghostty::Terminal;
use crate::protocol::CodexChatAnswer;

pub(super) struct Picker {
    pub(super) question: ChatQuestion,
    selected: usize,
}

impl Picker {
    pub(super) fn answer_bytes(&self, answer: &CodexChatAnswer) -> Option<Vec<u8>> {
        let q = &self.question;
        q.options.get(answer.option)?;
        let custom = q.custom_option == Some(answer.option);
        let advance = q.advance_option == Some(answer.option);
        if custom != answer.custom_text.is_some() || (advance && q.checked.is_empty()) {
            return None;
        }
        // Enter on Write-in opens the editor. Move to a regular choice first
        // when advancing a multi-select page from that row.
        let target = if advance {
            self.selected.min(q.custom_option?.checked_sub(1)?)
        } else {
            answer.option
        };
        let arrow = if target < self.selected {
            b"\x1b[A"
        } else {
            b"\x1b[B"
        };
        let mut bytes = arrow.repeat(target.abs_diff(self.selected));
        if let Some(text) = &answer.custom_text {
            if text.trim().is_empty()
                || text.len() > crate::protocol::MAX_CHAT_INPUT
                || text.chars().any(char::is_control)
            {
                return None;
            }
            bytes.extend_from_slice(b"\r\x1b[200~");
            bytes.extend_from_slice(text.as_bytes());
            bytes.extend_from_slice(b"\x1b[201~\r");
        } else {
            bytes.push(if q.multi_select && !advance {
                b' '
            } else {
                b'\r'
            });
        }
        Some(bytes)
    }
}

fn numbered(text: &str) -> Option<(usize, &str)> {
    let text = text.trim().strip_prefix("> ").unwrap_or(text.trim());
    let (number, value) = text.split_once(". ")?;
    Some((number.parse::<usize>().ok()?.checked_sub(1)?, value))
}

fn checkbox(value: &str) -> Option<(bool, &str)> {
    value
        .strip_prefix("[x] ")
        .map(|label| (true, label))
        .or_else(|| value.strip_prefix("[ ] ").map(|label| (false, label)))
}

pub(crate) fn row_matches(text: &str, index: usize, option: &ChatOption) -> bool {
    let label = compact(&option.label);
    let matches = |visible: &str| !visible.is_empty() && label.starts_with(&compact(visible));
    numbered(text).is_some_and(|(i, value)| {
        i == index && (matches(value) || checkbox(value).is_some_and(|(_, text)| matches(text)))
    })
}

fn matches_wrapped<'a>(
    first: &str,
    full: &str,
    rows: &mut impl Iterator<Item = (usize, &'a Row)>,
) -> bool {
    let full = compact(full);
    let mut visible = compact(first);
    while visible != full {
        if !full.starts_with(&visible) {
            return false;
        }
        let Some((_, row)) = rows.next() else {
            return false;
        };
        visible.push_str(&compact(&row.text));
    }
    true
}

fn question_footer(text: &str) -> bool {
    let mut hints = text.split('·').map(str::trim).peekable();
    if hints.next() != Some("↑/↓ Navigate") {
        return false;
    }
    let actions = [
        "← Back",
        "→ Next",
        "space Toggle",
        "enter Select",
        "enter Submit",
        "enter Submit All",
        "esc Skip",
    ];
    while let Some(hint) = hints.next() {
        // The final hint may end at the right edge of the pane.
        if !actions
            .iter()
            .any(|action| *action == hint || (hints.peek().is_none() && action.starts_with(hint)))
        {
            return false;
        }
    }
    true
}

fn picker(terminal: &Terminal, questions: &[ChatQuestion]) -> Option<Picker> {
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
    let first = history.saturating_sub(100);
    let end = history + usize::from(terminal.rows().ok()?);
    let rows: Vec<_> = (first..end)
        .map(|y| Row::read(terminal, y))
        .collect::<Option<_>>()?;
    let status = rows.iter().rposition(|r| !r.text.is_empty())?;
    if first + status < history || !rows[status].text.starts_with("esc to cancel") {
        return None;
    }
    let footer = rows[..status].iter().rposition(|r| !r.text.is_empty())?;
    // agy clips this line horizontally in a narrow pane. Permission and
    // trust dialogs have a different header and never have the page title.
    if !question_footer(&rows[footer].text) {
        return None;
    }
    let header = rows[..footer].windows(2).rposition(|r| {
        r[0].text == "Question"
            && r[1].text.starts_with("────")
            && r[1].text.chars().all(|c| c == '─')
    })?;
    let mut rows = rows[header + 2..footer]
        .iter()
        .enumerate()
        .filter(|(_, r)| !r.text.is_empty());
    let (_, title) = rows.next()?;
    let (page, title) = title.text.strip_prefix("Question ")?.split_once(':')?;
    let (page, count) = page.split_once('/')?;
    let page: usize = page.parse().ok()?;
    if count.parse::<usize>().ok()? != questions.len() {
        return None;
    }
    let mut question = questions.get(page.checked_sub(1)?)?.clone();
    if question.options.is_empty() || !matches_wrapped(title, &question.question, &mut rows) {
        return None;
    }

    let viewport = terminal.scrollbar().ok()?;
    let write_in = question.options.len();
    question.custom_option = Some(write_in);
    question.options.push(ChatOption {
        label: "Write-in...".into(),
        description: String::new(),
        row: None,
    });
    let mut selected = None;
    for (index, option) in question.options.iter_mut().enumerate() {
        let (y, row) = rows.next()?;
        let (number, label) = numbered(&row.text)?;
        let (checked, label) = if question.multi_select && index < write_in {
            checkbox(label)?
        } else {
            (false, label)
        };
        if number != index || !matches_wrapped(label, &option.label, &mut rows) {
            return None;
        }
        let abs = first + header + 2 + y;
        option.row = abs
            .checked_sub(viewport.offset)
            .filter(|y| *y < viewport.len)
            .and_then(|y| y.try_into().ok());
        if row.text.starts_with("> ") && selected.replace(index).is_some() {
            return None;
        }
        if checked {
            question.checked.push(index);
        }
    }
    if rows.next().is_some() {
        return None;
    }
    if question.multi_select {
        question.advance_option = Some(question.options.len());
        question.options.push(ChatOption {
            label: if page == questions.len() {
                "Submit All"
            } else {
                "Next"
            }
            .into(),
            description: String::new(),
            row: None,
        });
    }
    Some(Picker {
        question,
        selected: selected?,
    })
}

impl PaneRuntime {
    pub(super) fn agy_picker(&self, questions: &[ChatQuestion]) -> Option<Picker> {
        if questions.is_empty() {
            return None;
        }
        let core = self.terminal.ghostty.core.lock().ok()?;
        picker(&core.terminal, questions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(title: &str, labels: &[&str], multi_select: bool) -> ChatQuestion {
        ChatQuestion {
            id: format!("call:{title}"),
            header: "Question".into(),
            question: title.into(),
            options: labels
                .iter()
                .map(|label| ChatOption {
                    label: (*label).into(),
                    description: String::new(),
                    row: None,
                })
                .collect(),
            multi_select,
            ..Default::default()
        }
    }

    fn screen(form: &str) -> PaneRuntime {
        PaneRuntime::test_with_screen_bytes(
            48,
            18,
            format!("\x1b[?2004h{form}\r\nesc to cancel      Gemini 3.1 Pro · low").as_bytes(),
        )
    }

    fn answer(option: usize, custom: Option<&str>) -> CodexChatAnswer {
        CodexChatAnswer {
            question_id: "test".into(),
            option,
            custom_text: custom.map(str::to_owned),
        }
    }

    const FORM: &str = "Question\r\n──────────────────────────\r\n\r\nQuestion 1/1: Choose the color?\r\n\r\n> 1. Blue\r\n  2. Green\r\n  3. Write-in...\r\n\r\n  ↑/↓ Navigate · enter Select · esc Skip";

    #[tokio::test]
    async fn agy_single_select_matches_only_the_live_question() {
        let q = [question("Choose the color?", &["Blue", "Green"], false)];
        let picker = screen(FORM).agy_picker(&q).unwrap();
        assert_eq!(picker.question.options[1].row, Some(6));
        assert_eq!(picker.answer_bytes(&answer(1, None)).unwrap(), b"\x1b[B\r");
        assert_eq!(
            picker.answer_bytes(&answer(2, Some("红色"))).unwrap(),
            "\x1b[B\x1b[B\r\x1b[200~红色\x1b[201~\r".as_bytes()
        );
        assert!(picker.answer_bytes(&answer(2, Some("red\r"))).is_none());
        for invalid in [
            FORM.replace("Question\r\n", "Permission\r\n"),
            FORM.replace("Choose the color?", "Do you trust this folder?"),
            FORM.replace("2. Green", "2. Stale"),
            FORM.replace("enter Select · esc Skip", "tab Amend · f full diff"),
            FORM.replace(
                "↑/↓ Navigate · enter Select · esc Skip",
                "enter Submit All · esc Back",
            ),
        ] {
            assert!(screen(&invalid).agy_picker(&q).is_none());
        }
    }

    #[tokio::test]
    async fn agy_multi_select_tracks_checks_and_advances_without_opening_write_in() {
        let qs = [
            question(
                "Select the shapes?",
                &["Circle", "Square", "Triangle"],
                true,
            ),
            question("Choose the color?", &["Blue", "Green"], false),
        ];
        // agy clips the hint line to the available pane width.
        let form = "Question\r\n──────────────────────────\r\n\r\nQuestion 1/2: Select the shapes?\r\n\r\n  1. [ ] Circle\r\n  2. [x] Square\r\n  3. [ ] Triangle\r\n> 4. Write-in...\r\n\r\n  ↑/↓ Navigate · → Next · space Toggle";
        let picker = screen(form).agy_picker(&qs).unwrap();
        assert_eq!(picker.question.checked, [1]);
        assert_eq!(picker.question.advance_option, Some(4));
        assert_eq!(picker.question.options[4].label, "Next");
        assert_eq!(picker.question.options[4].row, None);
        assert_eq!(
            picker.answer_bytes(&answer(1, None)).unwrap(),
            b"\x1b[A\x1b[A "
        );
        assert_eq!(picker.answer_bytes(&answer(4, None)).unwrap(), b"\x1b[A\r");
    }

    #[tokio::test]
    async fn agy_question_checks_wrapped_title_and_all_option_lines() {
        let q = [question(
            "Choose the color?",
            &["Blue and navy", "Green"],
            false,
        )];
        let form = FORM
            .replace("Choose the color?", "Choose the\r\ncolor?")
            .replace("1. Blue", "1. Blue and\r\nnavy");
        let picker = screen(&form).agy_picker(&q).unwrap();
        assert_eq!(picker.question.options[1].row, Some(8));
        assert!(row_matches("> 1. Blue and", 0, &picker.question.options[0]));
        assert!(!row_matches("2. Blue and", 0, &picker.question.options[0]));
        assert!(screen(&form.replace("navy", "else"))
            .agy_picker(&q)
            .is_none());
    }
}
