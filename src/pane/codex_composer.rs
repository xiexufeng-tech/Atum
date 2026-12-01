//! Validate the live Codex composer before sending a message from another input surface.
use super::terminal::GhosttyPaneCore;
use super::PaneRuntime;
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

impl PaneRuntime {
    pub(crate) fn codex_composer_empty(&self) -> bool {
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
        let GhosttyPaneCore {
            render_state,
            terminal,
            ..
        } = &mut *core;
        if !terminal
            .mode_get(crate::ghostty::MODE_BRACKETED_PASTE)
            .unwrap_or(false)
            || terminal
                .mode_get(crate::ghostty::MODE_SYNCHRONIZED_OUTPUT)
                .unwrap_or(true)
            || render_state.update(terminal).is_err()
        {
            return false;
        }
        empty_composer(render_state).unwrap_or(false)
    }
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
                if text != "›" || !style.bold || style.faint {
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
        PaneRuntime::test_with_screen_bytes(60, 10, ansi.as_bytes()).codex_composer_empty()
    }

    #[tokio::test]
    async fn codex_composer_requires_the_live_editable_prompt() {
        let prompt = "\x1b[1m›\x1b[0m ";
        let footer = "\r\n\r\n  \x1b[1m?\x1b[0m for shortcuts";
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
