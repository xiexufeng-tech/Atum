//! A temporary preview of the CLI's rendered plain-text reply, bounded by the
//! most recent confirmed user bubble and the live composer. Never persist it.
use super::PaneRuntime;
use crate::ghostty::{CellStyle, CellWide, Terminal};

struct Row {
    text: String,
    first: CellStyle,
    plain_body: bool,
    user_background: bool,
    wrapped: bool,
}

impl Row {
    fn read(terminal: &Terminal, y: usize) -> Option<Self> {
        let mut row = Self {
            text: String::new(),
            first: CellStyle::default(),
            plain_body: true,
            user_background: false,
            wrapped: false,
        };
        row.wrapped = terminal
            .visit_styled_screen_row(y.try_into().ok()?, |x, wide, points, style| {
                if matches!(wide, CellWide::SpacerHead | CellWide::SpacerTail) {
                    return;
                }
                if x == 0 {
                    row.first = style;
                    row.user_background = style.bg_color.is_some();
                }
                let start = row.text.len();
                if points.is_empty() {
                    row.text.push(' ');
                } else {
                    row.text
                        .extend(points.iter().filter_map(|v| char::from_u32(*v)));
                }
                if x >= 2 && !row.text[start..].trim().is_empty() {
                    row.plain_body &= style == CellStyle::default();
                    row.user_background &=
                        style.bg_color.is_some() && style.bg_color == row.first.bg_color;
                }
            })
            .ok()?;
        row.text.truncate(row.text.trim_end().len());
        Some(row)
    }

    fn composer(&self) -> bool {
        self.text.starts_with(['›', '»'])
            && self.first.bold
            && !self.first.faint
            && self.first.bg_color.is_none()
    }

    fn user(&self) -> bool {
        self.text.starts_with("› ") && self.first.bold && self.first.faint && self.user_background
    }

    fn assistant(&self) -> bool {
        self.text.starts_with("• ")
            && self.first
                == CellStyle {
                    faint: true,
                    ..CellStyle::default()
                }
            && self.plain_body
    }
}

impl PaneRuntime {
    pub(crate) fn claude_live_reply(&self, question: &str) -> Option<String> {
        let core = self.terminal.ghostty.core.lock().ok()?;
        let terminal = &core.terminal;
        if terminal
            .mode_get(crate::ghostty::MODE_SYNCHRONIZED_OUTPUT)
            .ok()?
        {
            return None;
        }
        let cols = usize::from(terminal.cols().ok()?).max(1);
        let y = terminal
            .scrollback_rows()
            .ok()?
            .checked_add(usize::from(terminal.cursor_y().ok()?))?;
        let rule = |y| {
            Row::read(terminal, y).is_some_and(|r| {
                r.text.chars().take_while(|c| *c == '─').count() >= cols.saturating_sub(1).max(3)
            })
        };
        let composer = Row::read(terminal, y)?;
        if composer.first.bg_color.is_some()
            || !composer.text.starts_with('❯')
            || !rule(y.checked_sub(1)?)
            || !rule(y + 1)
        {
            return None;
        }
        let mut body = Vec::new();
        for line in (y.saturating_sub((24_000 / cols).min(256))..y - 1).rev() {
            let row = Row::read(terminal, line)?;
            let user = row.text.starts_with("❯ ") && row.user_background;
            body.push(row);
            if user {
                body.reverse();
                return extract_claude(&body, question);
            }
        }
        None
    }

    pub(crate) fn codex_live_reply(&self, question: &str) -> Option<String> {
        let core = self.terminal.ghostty.core.lock().ok()?;
        let terminal = &core.terminal;
        if terminal
            .mode_get(crate::ghostty::MODE_SYNCHRONIZED_OUTPUT)
            .ok()?
        {
            return None;
        }
        let cols = usize::from(terminal.cols().ok()?).max(1);
        let composer_y = terminal
            .scrollback_rows()
            .ok()?
            .checked_add(usize::from(terminal.cursor_y().ok()?))?;
        if !Row::read(terminal, composer_y)?.composer() {
            return None;
        }

        // Only search backwards from the live cursor, including recent scrollback.
        // An older composer elsewhere in the transcript cannot authorize a preview.
        let mut body = Vec::new();
        for y in (composer_y.saturating_sub((24_000 / cols).min(256))..composer_y).rev() {
            let row = Row::read(terminal, y)?;
            if row.composer() {
                return None;
            }
            let user = row.user();
            body.push(row);
            if user {
                body.reverse();
                return extract(&body, question);
            }
        }
        None
    }
}

// Claude renders completed paragraphs during streaming. A colored bullet and a
// plain body distinguish them from tool titles and their indented output.
fn extract_claude(rows: &[Row], question: &str) -> Option<String> {
    let (user, mut rest) = rows.split_first()?;
    let mut remaining = question
        .trim()
        .strip_prefix(user.text.strip_prefix("❯ ")?.trim())?;
    while !remaining.trim().is_empty() {
        let (next, tail) = rest.split_first()?;
        if !next.user_background {
            return None;
        }
        remaining = remaining.trim_start().strip_prefix(next.text.trim())?;
        rest = tail;
    }
    let first = rest.iter().position(|row| !row.text.is_empty())?;
    let (reply, following) = rest[first..].split_first()?;
    let bullet = reply.first;
    if bullet.fg_color.is_none() || bullet.bg_color.is_some() || bullet.bold || !reply.plain_body {
        return None;
    }
    let mut text = reply.text.strip_prefix("⏺ ")?.to_owned();
    let mut wrapped = reply.wrapped;
    let mut chrome = false;
    for row in following {
        let status = row.text.trim_start();
        if row.text.starts_with(char::is_whitespace)
            && status.contains(" · /effort")
            && !row.plain_body
            || row.first.fg_color.is_some()
                && status.starts_with(['·', '✢', '✳', '✶', '✻', '✽', '✷', '✸', '✹', '✺', '✴', '✼'])
                && (status.contains('…') || status.contains(" · done "))
        {
            chrome = true;
            continue;
        }
        if chrome {
            if !status.is_empty() {
                return None;
            }
            continue;
        }
        if !row.plain_body {
            return None;
        }
        if wrapped {
            text.push_str(&row.text);
        } else {
            let line = if row.text.is_empty() {
                ""
            } else {
                row.text.strip_prefix("  ")?
            };
            text.push('\n');
            text.push_str(line);
        }
        wrapped = row.wrapped;
    }
    text.truncate(text.trim_end().len());
    (!text.is_empty() && text.len() <= 24 * 1024).then_some(text)
}

fn extract(rows: &[Row], question: &str) -> Option<String> {
    let (user, rest) = rows.split_first()?;
    let mut remaining = question
        .trim()
        .strip_prefix(user.text.strip_prefix("› ")?.trim())?;
    let mut rest = rest;
    while !remaining.is_empty() {
        let (next, tail) = rest.split_first()?;
        if !next.user_background {
            return None;
        }
        let line = next.text.trim();
        remaining = remaining.trim_start().strip_prefix(line)?;
        rest = tail;
    }
    let first = rest.iter().position(|r| !r.text.is_empty())?;
    let last = rest.iter().rposition(|r| !r.text.is_empty())?;
    let (reply, following) = rest[first..=last].split_first()?;
    if !reply.assistant() {
        return None;
    }
    let mut text = reply.text.strip_prefix("• ")?.to_owned();
    let mut wrapped = reply.wrapped;
    for row in following {
        if !row.plain_body {
            return None;
        }
        if wrapped {
            text.push_str(&row.text);
        } else {
            // Codex also hard-wraps paragraphs with a two-column hanging indent.
            // Preserve those displayed line breaks and remove just the layout indent.
            let content = if row.text.is_empty() {
                ""
            } else {
                row.text.strip_prefix("  ")?
            };
            text.push('\n');
            text.push_str(content);
        }
        wrapped = row.wrapped;
    }
    (!text.trim().is_empty() && text.len() <= 24 * 1024).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(mode: &str, body: &str, question: &str) -> Option<String> {
        let screen = format!("{mode}\x1b[1;2;48;5;8m› \x1b[0;48;5;8m最新问题\x1b[0m\r\n\r\n{body}\r\n\r\n\x1b[1m›\x1b[0m draft stays private");
        PaneRuntime::test_with_screen_bytes(80, 12, screen.as_bytes()).codex_live_reply(question)
    }

    #[tokio::test]
    async fn claude_live_reads_only_visible_reply_paragraphs_from_the_current_turn() {
        let rule = "─".repeat(80);
        let preview = |body: &str, question: &str| {
            // Claude Code 2.1.326 dark-theme user bubble, assistant bullet, and composer.
            let screen = format!("\x1b[48;5;237;38;5;246m❯ \x1b[38;5;15m最新问题\x1b[0m\r\n\r\n{body}\r\n\r\n\x1b[38;5;246m· Working… (1s)\x1b[0m\r\n\x1b[38;5;244m{rule}\x1b[0m\r\n❯ private draft\r\n\x1b[38;5;244m{rule}\x1b[0m\x1b[7;3H");
            PaneRuntime::test_with_screen_bytes(80, 12, screen.as_bytes())
                .claude_live_reply(question)
        };
        let reply = "\x1b[38;5;15m⏺\x1b[0m First visible paragraph.";
        // The prompt cursor is on row seven after the user, blank, reply, blank,
        // busy status, and divider.
        assert_eq!(
            preview(reply, "最新问题").as_deref(),
            Some("First visible paragraph.")
        );
        assert_eq!(preview(reply, "old question"), None);
        assert_eq!(
            preview("\x1b[38;5;15m⏺\x1b[1m Bash\x1b[0m secret", "最新问题"),
            None
        );
        assert_eq!(preview("  ⎿ tool output", "最新问题"), None);
    }

    #[tokio::test]
    async fn codex_live_selects_only_the_current_plain_reply() {
        let reply = "\x1b[2m• \x1b[0m你好 👋\r\n  下一行";
        for mode in ["", "\x1b[?1049h"] {
            assert_eq!(
                preview(mode, reply, "最新问题").as_deref(),
                Some("你好 👋\n下一行")
            );
            assert_eq!(preview(mode, reply, "earlier question"), None);
            for unsafe_body in [
                "\x1b[2m• \x1b[0;1mRunning\x1b[0m pwd\r\n  secret",
                "\x1b[2m• Thinking about private material\x1b[0m",
                "\x1b[2m• \x1b[0mOpening\r\n\x1b[2m• \x1b[1mRan tool\x1b[0m",
                "\x1b[2m• \x1b[0mOpening\r\n  \x1b[31msecret\x1b[0m",
                "  tool output only",
            ] {
                assert_eq!(preview(mode, unsafe_body, "最新问题"), None);
            }
        }
    }
}
