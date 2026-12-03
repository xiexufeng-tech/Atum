//! Validate the live agent composer before sending a message from another input surface.
use super::terminal::GhosttyPaneCore;
use super::PaneRuntime;
use crate::codex_transcript::ChatProvider;
use crate::ghostty::{RenderState, RowCells, RowIterator};
use std::time::Duration;

#[derive(Clone, Copy)]
pub(super) struct QueuedInput {
    pub(super) revision: u64,
    pub(super) queued: std::time::Instant,
    pub(super) question_shortcut: bool,
}

impl QueuedInput {
    pub(super) fn may_be_pending(self, revision: u64) -> bool {
        self.revision == revision || self.queued.elapsed() < Duration::from_millis(120)
    }
}

pub(super) fn waiting_for_startup(screen: &str) -> bool {
    screen.trim_end().lines().next_back().is_some_and(|footer| {
        footer
            .split_whitespace()
            .eq(["Waiting", "for", "startup", "·", "esc", "cancel"])
    })
}

pub(crate) enum AttachmentEditor {
    Text(String),
    MediaCount(usize),
}

impl PaneRuntime {
    pub(crate) fn chat_input_time(&self) -> Option<std::time::Instant> {
        self.last_composer_input.get().map(|input| input.queued)
    }

    pub(crate) fn chat_attachment_editor(
        &self,
        provider: ChatProvider,
    ) -> Option<AttachmentEditor> {
        let _guard = self.content_write_lock.lock().ok()?;
        let seq = self.content_seq();
        if !seq.is_multiple_of(2)
            || self
                .last_composer_input
                .get()
                .is_some_and(|input| input.may_be_pending(seq))
        {
            return None;
        }
        let mut core = self.terminal.ghostty.core.lock().ok()?;
        if provider == ChatProvider::Antigravity {
            let (terminal, render) = composer_frame(&mut core)?;
            return agy_attachment_count(terminal, render).map(AttachmentEditor::MediaCount);
        }
        attachment_editor_at_cursor(&core.terminal, provider).map(AttachmentEditor::Text)
    }

    /// Called only after the empty-composer check has failed. Recognize actual
    /// editor content separately from a menu or a frame that is still refreshing.
    pub(crate) fn chat_has_draft(&self, provider: ChatProvider) -> bool {
        if provider != ChatProvider::Antigravity {
            return matches!(self.chat_attachment_editor(provider), Some(AttachmentEditor::Text(text)) if !text.is_empty());
        }
        let Ok(_guard) = self.content_write_lock.lock() else {
            return false;
        };
        let Ok(mut core) = self.terminal.ghostty.core.lock() else {
            return false;
        };
        let Some((terminal, render)) = composer_frame(&mut core) else {
            return false;
        };
        agy_attachment_count(terminal, render).is_some_and(|n| n > 0)
            || agy_draft(terminal, render).unwrap_or(false)
    }

    pub(crate) fn chat_composer_empty(&self, provider: ChatProvider) -> bool {
        let Ok(_output) = self.content_write_lock.lock() else {
            return false;
        };
        let observed = self.content_seq();
        if !observed.is_multiple_of(2) {
            return false;
        }
        if let Some(input) = self.last_composer_input.get() {
            // A queued key is not necessarily reflected by the current terminal frame.
            if input.may_be_pending(observed) {
                return false;
            }
        }
        let Ok(mut core) = self.terminal.ghostty.core.lock() else {
            return false;
        };
        let Some((terminal, render_state)) = composer_frame(&mut core) else {
            return false;
        };
        match provider {
            ChatProvider::Codex => empty_composer(render_state),
            ChatProvider::Claude => empty_claude_composer(render_state),
            ChatProvider::Antigravity => {
                agy_attachment_count(terminal, render_state).map(|n| n == 0)
            }
        }
        .unwrap_or(false)
    }
}

fn composer_frame(core: &mut GhosttyPaneCore) -> Option<(&crate::ghostty::Terminal, &RenderState)> {
    let terminal = &core.terminal;
    if !terminal
        .mode_get(crate::ghostty::MODE_BRACKETED_PASTE)
        .ok()?
        || terminal
            .mode_get(crate::ghostty::MODE_SYNCHRONIZED_OUTPUT)
            .ok()?
    {
        return None;
    }
    core.render_state.update(terminal).ok()?;
    Some((terminal, &core.render_state))
}

// agy renders its attachment list immediately above the top rule. Its composer
// stays visible during generation, so also require the idle shortcut footer.
fn agy_attachment_count(
    terminal: &crate::ghostty::Terminal,
    render: &RenderState,
) -> Option<usize> {
    use super::codex_question::Row;
    let cursor = render.cursor().ok()?;
    let pos = cursor.viewport?;
    if !cursor.visible || pos.wide_tail || pos.x != 2 {
        return None;
    }
    let y = terminal.scrollback_rows().ok()? + usize::from(pos.y);
    let width = usize::from(terminal.cols().ok()?);
    let prompt = Row::read(terminal, y)?;
    let rule = |row: Row| row.text.chars().eq(std::iter::repeat_n('─', width));
    if prompt.indent != Some(0)
        || !matches!(
            prompt.text.as_str(),
            ">" | "> Accept-edits mode: file edits auto-approved (shift+tab to cycle)"
                | "> Plan mode: research & plan only (shift+tab to cycle)"
        )
        || !rule(Row::read(terminal, y.checked_sub(1)?)?)
        || !rule(Row::read(terminal, y + 1)?)
        || !Row::read(terminal, y + 2)?
            .text
            .starts_with("? for shortcuts")
    {
        return None;
    }
    let Some(mut index) = y.checked_sub(2) else {
        return Some(0);
    };
    let mut row = Row::read(terminal, index)?;
    if row.text == "(ctrl+o to collapse)" {
        // Expanded lists have one numbered row per attachment.
        for _ in 0..=crate::protocol::MAX_CHAT_ATTACHMENTS {
            index = index.checked_sub(1)?;
            row = Row::read(terminal, index)?;
            if row.text.starts_with("▾ 📎 ") {
                break;
            }
        }
        let count = row
            .text
            .strip_prefix("▾ 📎 ")?
            .strip_suffix(" Media(s) attached")?;
        return count.parse().ok();
    }
    if let Some(summary) = row.text.strip_prefix("▸ 📎 ") {
        return summary.split_once(" media attached")?.0.parse().ok();
    }
    Some(0)
}

fn agy_draft(terminal: &crate::ghostty::Terminal, render: &RenderState) -> Option<bool> {
    use super::codex_question::Row;
    let cursor = render.cursor().ok()?.viewport?;
    let y = terminal.scrollback_rows().ok()? + usize::from(cursor.y);
    let width = usize::from(terminal.cols().ok()?);
    let is_rule = |row: &Row| row.text.chars().eq(std::iter::repeat_n('─', width));
    // A multi-line input keeps the same bounding rules and idle shortcut footer.
    let mut has_text = false;
    let mut found_prompt = false;
    for index in (y.saturating_sub(12)..=y).rev() {
        let row = Row::read(terminal, index)?;
        if row.indent == Some(0) && row.text.starts_with('>') {
            found_prompt = is_rule(&Row::read(terminal, index.checked_sub(1)?)?);
            has_text |= !row.text.trim_start_matches('>').trim().is_empty();
            break;
        }
        has_text |= !row.text.is_empty();
    }
    if !found_prompt {
        return Some(false);
    }
    for index in y + 1..=y + 13 {
        let row = Row::read(terminal, index)?;
        if is_rule(&row) {
            return Some(
                has_text
                    && Row::read(terminal, index + 1)?
                        .text
                        .starts_with("? for shortcuts"),
            );
        }
        has_text |= !row.text.is_empty();
    }
    Some(false)
}

// Both CLIs resolve a pasted path asynchronously. Only submit when the live
// editor contains exactly the native attachment chips, including wrapped rows.
fn attachment_editor_at_cursor(
    terminal: &crate::ghostty::Terminal,
    provider: ChatProvider,
) -> Option<String> {
    use super::codex_question::Row;
    if !terminal
        .mode_get(crate::ghostty::MODE_BRACKETED_PASTE)
        .ok()?
        || terminal
            .mode_get(crate::ghostty::MODE_SYNCHRONIZED_OUTPUT)
            .ok()?
    {
        return None;
    }
    let y = terminal.scrollback_rows().ok()? + usize::from(terminal.cursor_y().ok()?);
    let prompts: &[char] = match provider {
        ChatProvider::Codex => &['›', '»'],
        ChatProvider::Claude => &['❯'],
        ChatProvider::Antigravity => return None,
    };
    let mut parts = Vec::new();
    for row_y in (y.saturating_sub(12)..=y).rev() {
        let row = Row::read(terminal, row_y)?;
        if let Some(body) = row
            .text
            .strip_prefix(prompts)
            .filter(|_| row.indent == Some(0))
        {
            if provider == ChatProvider::Codex && (!row.first_style.bold || row.first_style.faint) {
                return None;
            }
            if provider == ChatProvider::Claude {
                let rule = Row::read(terminal, row_y.checked_sub(1)?)?;
                if !rule.text.starts_with("───") || !rule.text.chars().all(|ch| ch == '─') {
                    return None;
                }
            }
            parts.push(body.to_owned());
            let compact: String = parts
                .iter()
                .rev()
                .flat_map(|s| s.chars())
                .filter(|c| !c.is_whitespace())
                .collect();
            return Some(compact);
        }
        parts.push(row.text);
    }
    None
}

// Claude draws its own cursor inside a one-line input box. Checking both rules
// also rejects a multiline draft with an empty first line.
fn empty_claude_composer(render: &RenderState) -> Option<bool> {
    let rendered_cursor = render.cursor().ok()?;
    let cursor = rendered_cursor.viewport?;
    if cursor.x != 2 || cursor.y == 0 || cursor.wide_tail {
        return Some(false);
    }
    let mut iterator = RowIterator::new().ok()?;
    let mut storage = RowCells::new().ok()?;
    let mut rows = render.populate_row_iterator(&mut iterator).ok()?;
    let mut bytes = Vec::new();
    let mut text = String::new();
    for y in 0..=usize::from(cursor.y) + 1 {
        if !rows.next() {
            return None;
        }
        let prompt_y = usize::from(cursor.y);
        if y + 1 < prompt_y {
            continue;
        }
        let mut cells = rows.populate_cells(&mut storage).ok()?;
        let mut col = 0;
        let mut native_separator = false;
        while cells.next() {
            cells.grapheme_text_into(&mut bytes, &mut text).ok()?;
            let valid = if y != prompt_y {
                text == "─"
            } else {
                match col {
                    0 => text == "❯",
                    1 => {
                        native_separator = text == "\u{a0}";
                        text.trim().is_empty()
                    }
                    2 => {
                        text.trim().is_empty()
                            && (cells.style().ok()?.inverse
                                || (native_separator && !rendered_cursor.visible))
                    }
                    _ => text.trim().is_empty(),
                }
            };
            if !valid {
                return Some(false);
            }
            col += 1;
        }
        if col < 3 {
            return Some(false);
        }
    }
    Some(true)
}

fn empty_composer(render: &RenderState) -> Option<bool> {
    let cursor = render.cursor().ok()?;
    let pos = cursor.viewport?;
    // The two leading cells are the bold Codex prompt and a separator.
    if !cursor.visible || pos.x != 2 || pos.wide_tail {
        return Some(false);
    }
    let mut iter = RowIterator::new().ok()?;
    let mut storage = RowCells::new().ok()?;
    let mut rows = render.populate_row_iterator(&mut iter).ok()?;
    for _ in 0..=pos.y {
        if !rows.next() {
            return None;
        }
    }
    let mut cells = rows.populate_cells(&mut storage).ok()?;
    let mut text = String::new();
    let mut bytes = Vec::new();
    let mut has_placeholder = false;
    let mut col = 0;
    while cells.next() {
        cells.grapheme_text_into(&mut bytes, &mut text).ok()?;
        match col {
            0 => {
                let style = cells.style().ok()?;
                if !matches!(text.as_str(), "›" | "»") || !style.bold || style.faint {
                    return Some(false);
                }
            }
            1 if !text.trim().is_empty() => return Some(false),
            _ if !text.trim().is_empty() => {
                // Codex renders editable text at normal intensity, including when
                // the user has moved Home to the start of an existing draft.
                if !cells.style().ok()?.faint {
                    return Some(false);
                }
                has_placeholder = true;
            }
            _ => {}
        }
        col += 1;
    }
    if col < 3 {
        return Some(false);
    }
    if has_placeholder {
        return Some(true);
    }

    // A blank first line is also possible in a multiline draft. An empty
    // composer has a single padding row followed by the Codex footer.
    if !rows.next() {
        return Some(false);
    }
    let mut cells = rows.populate_cells(&mut storage).ok()?;
    while cells.next() {
        cells.grapheme_text_into(&mut bytes, &mut text).ok()?;
        if !text.trim().is_empty() {
            return Some(false);
        }
    }
    for _ in 0..2 {
        if !rows.next() {
            break;
        }
        let mut cells = rows.populate_cells(&mut storage).ok()?;
        let mut footer = String::new();
        let mut styled_shortcut = false;
        while cells.next() {
            cells.grapheme_text_into(&mut bytes, &mut text).ok()?;
            if text == "?" && cells.style().ok()?.bold {
                styled_shortcut = true;
            }
            footer.push_str(&text);
        }
        if styled_shortcut && footer.contains("? for shortcuts") {
            return Some(true);
        }
    }
    Some(false)
}

pub(super) fn input_may_edit_composer(bytes: &[u8]) -> bool {
    if bytes.is_empty() || matches!(bytes, b"\x1b[I" | b"\x1b[O") || bytes.starts_with(b"\x1b[<") {
        return false;
    }
    if bytes.starts_with(b"\x1b[") && bytes.ends_with(b"u") && bytes.len() <= 128 {
        if let Some(key) = std::str::from_utf8(bytes)
            .ok()
            .and_then(crate::input::parse_terminal_key_sequence)
        {
            return key.kind != crossterm::event::KeyEventKind::Release
                && !matches!(key.code, crossterm::event::KeyCode::Modifier(_));
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn occupied_screen(screen: &str, cursor: &str) -> bool {
        let ansi = format!("\x1b[?2004h{screen}{cursor}");
        PaneRuntime::test_with_screen_bytes(60, 10, ansi.as_bytes())
            .chat_composer_empty(ChatProvider::Codex)
    }

    #[test]
    fn codex_chat_waits_only_for_the_live_startup_footer() {
        let pending = "› hello\n\n  Waiting for startup  · esc cancel\n\n";
        assert!(waiting_for_startup(pending));
        assert!(!waiting_for_startup(&format!("{pending}› next")));
    }

    #[tokio::test]
    async fn agy_chat_only_submits_the_idle_composer_and_its_own_media() {
        let width = 72;
        let rule = "─".repeat(width);
        for (above, prompt, footer, expected) in [
            ("", ">", "? for shortcuts", Some(0)),
            ("", "> local draft", "? for shortcuts", None),
            ("", ">\r\n  new line", "? for shortcuts", None),
            ("", ">", "esc to cancel", None),
            ("", "> 1. Yes", "↑/↓ Navigate · enter Confirm", None),
            ("  ▸ 📎 1 media attached (file, 70 B, image/png)", ">", "? for shortcuts", Some(1)),
            ("  ▸ 📎 2 media attached  (ctrl+o to expand)", ">", "? for shortcuts", Some(2)),
            ("  ▾ 📎 1 Media(s) attached\r\n    1. file · 70 B · image/png\r\n  (ctrl+o to collapse)", ">", "? for shortcuts", Some(1)),
        ] {
            let prompt_line = above.lines().count().max(1) + 2;
            let frame = format!("\x1b[?2004h{above}\r\n{rule}\r\n{prompt}\r\n{rule}\r\n{footer}\x1b[{prompt_line};3H");
            let pane = PaneRuntime::test_with_screen_bytes(width as u16, 12, frame.as_bytes());
            assert_eq!(pane.chat_composer_empty(ChatProvider::Antigravity), expected == Some(0));
            if prompt == "> local draft" || prompt.contains("new line") {
                assert!(pane.chat_has_draft(ChatProvider::Antigravity));
            }
            let observed = match pane.chat_attachment_editor(ChatProvider::Antigravity) {
                Some(AttachmentEditor::MediaCount(n)) => Some(n),
                _ => None,
            };
            assert_eq!(observed, expected, "{above:?}, {prompt:?}, {footer:?}");
        }
    }

    #[tokio::test]
    async fn claude_chat_requires_empty_native_input_between_its_dividers() {
        let rule = "─".repeat(32);
        let cursor = "\x1b[7m \x1b[27m";
        for (body, usable) in [
            (format!("❯\u{a0}{cursor}"), true),
            ("❯\u{a0} ".into(), true),
            (format!("❯\u{a0}{cursor}draft"), false),
            (format!("❯\u{a0}{cursor}\r\n  草稿"), false),
            ("❯  ".to_owned(), false),
            (format!("  ❯ {cursor}1. Yes"), false),
        ] {
            let frame = format!("\x1b[?2004h\x1b[?25l{rule}\r\n{body}\r\n{rule}\x1b[2;3H");
            assert_eq!(
                PaneRuntime::test_with_screen_bytes(32, 8, frame.as_bytes())
                    .chat_composer_empty(ChatProvider::Claude),
                usable,
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn codex_composer_requires_the_live_editable_prompt() {
        let prompt = "\x1b[1m›\x1b[0m ";
        let footer = "\r\n\r\n  \x1b[1m?\x1b[0m for shortcuts";
        let advanced = "\x1b[1m»\x1b[0m ";
        assert!(occupied_screen(
            &format!("{advanced}\x1b[2mAsk Codex to do anything\x1b[0m{footer}"),
            "\x1b[1;3H"
        ));
        assert!(!occupied_screen(
            &format!("{advanced}draft{footer}"),
            "\x1b[1;3H"
        ));
        for mode in ["", "\x1b[?1049h"] {
            let screen = |body: &str| format!("{mode}{prompt}{body}{footer}");
            assert!(occupied_screen(
                &screen("\x1b[2mAsk Codex to do anything\x1b[0m"),
                "\x1b[1;3H"
            ));
            assert!(occupied_screen(
                &screen("\x1b[2m请描述任务\x1b[0m"),
                "\x1b[1;3H"
            ));
            assert!(occupied_screen(&screen(""), "\x1b[1;3H"));
            assert!(!occupied_screen(
                &screen("Ask Codex to do anything"),
                "\x1b[1;3H"
            ));
            assert!(!occupied_screen(&screen("草稿"), "\x1b[1;3H"));
            assert!(!occupied_screen(&screen("\r\n  第二行"), "\x1b[1;3H"));
            assert!(!occupied_screen(&screen(""), "\x1b[?25l\x1b[1;3H"));
            assert!(!occupied_screen(&screen(""), "\x1b[?2026h\x1b[1;3H"));
            assert!(!occupied_screen(
                &format!("{mode}{prompt}1. Yes, proceed"),
                "\x1b[1;3H"
            ));
        }
    }
}
