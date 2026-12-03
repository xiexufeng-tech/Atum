use super::NativeFrame;

impl NativeFrame {
    /// Read only the card printed by this confirmed /status command. Its echo
    /// follows the pre-command transcript, including when the card scrolls up.
    pub(crate) fn codex_status_permission(&self, before: &Self) -> Option<String> {
        if self.revision == before.revision || self.input != before.input {
            return None;
        }
        let draft = before.cursor_row?;
        if !matches!(before.rows.get(draft)?.as_str(), "› /status" | "» /status") {
            return None;
        }
        let suggestion = before.rows[..draft].iter().rposition(|s| {
            s.strip_prefix("› /status")
                .or_else(|| s.strip_prefix("» /status"))
                .is_some_and(|description| {
                    description.starts_with("  ") && !description.trim().is_empty()
                })
        })?;
        let prompt = self.cursor_row?;
        let echo = self
            .rows
            .get(..prompt)?
            .iter()
            .rposition(|s| s == "/status")?;
        let echo_row = *self.screen_rows.get(echo)?;
        let suggestion_row = *before.screen_rows.get(suggestion)?;
        if echo_row > suggestion_row
            || self.indents.get(echo)? != &0
            || self.indents.get(prompt)? != &0
            || !self.rows.get(prompt)?.starts_with(['›', '»'])
        {
            return None;
        }
        // In full-screen mode the input stays at the bottom. Codex appends
        // its response directly after the existing transcript, above the old
        // completion list. Inline mode can reuse the completion row itself.
        if let Some(last) = suggestion.checked_sub(1) {
            let previous = echo.checked_sub(1)?;
            if self.screen_rows.get(previous)? != before.screen_rows.get(last)?
                || self.rows.get(previous)? != before.rows.get(last)?
            {
                return None;
            }
        } else if echo_row != suggestion_row {
            return None;
        }
        let card = self.rows.get(echo + 1..prompt)?;
        let indents = self.indents.get(echo + 1..prompt)?;
        if indents.contains(&0) {
            return None;
        }
        let version = card
            .first()?
            .strip_prefix(">_ OpenAI Codex (v")?
            .strip_suffix(')')?;
        if !version.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        let margin = *indents.first()?;
        let mut fields = card
            .iter()
            .zip(indents)
            .enumerate()
            .filter(|(_, (_, indent))| **indent == margin);
        let mut field = |name: &str| {
            fields
                .find(|(_, (line, _))| line.starts_with(name))
                .map(|(i, _)| i)
        };
        field("Model:")?;
        field("Directory:")?;
        let permissions = field("Permissions:")?;
        field("Agents.md:")?;
        let session = field("Session:")?;
        field("Token usage:")?;
        // A path, account name or assistant text can contain a label. Require
        // the native card's session UUID as well as its aligned, ordered fields.
        let value = |row: usize, separator: &str| -> Option<String> {
            let mut text = card[row].split_once(':')?.1.trim().to_owned();
            for (line, indent) in card[row + 1..].iter().zip(&indents[row + 1..]) {
                if *indent <= margin {
                    break;
                }
                if !text.is_empty() {
                    text.push_str(separator);
                }
                text.push_str(line);
            }
            Some(text)
        };
        if !crate::codex_transcript::valid_session_id(&value(session, "")?) {
            return None;
        }
        let permission = value(permissions, " ")?;
        if permission.is_empty()
            || permission.len() > 256
            || permission.chars().any(char::is_control)
        {
            return None;
        }
        let preset = match permission.as_str() {
            "Workspace (Ask for approval)" => "Ask for approval",
            "Workspace (Approve for me)" => "Approve for me",
            "Read Only (Ask for approval)" | "Read Only (Approve for me)" => "Read Only",
            _ => return Some(permission),
        };
        Some(preset.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARD: &str = "/status\n  >_ OpenAI Codex (v0.173.0)\n  Model:               GPT-6.2-Astra\n  Directory:           /tmp/example\n  Permissions:         Read Only (never)\n  Agents.md:           <none>\n  Collaboration mode:  Default\n  Session:\n                       01a23bd3-3259-7f21-8b\n                       be-5acbcf21b493\n  Token usage:         0 total  (0 input + 0\n                       output)\n  Limits:              data not available yet";
    const DRAFT: &str = "› /status      show current session\n               configuration and token usage\n  /statusline  configure which items appear\n               in the status line\n› /status";

    fn frame(text: &str, first: usize, revision: u64) -> NativeFrame {
        let rows = text
            .lines()
            .map(|line| line.trim().to_owned())
            .collect::<Vec<_>>();
        NativeFrame {
            revision,
            input: 0,
            cursor_row: Some(rows.len() - 1),
            screen_rows: (first..first + rows.len()).collect(),
            indents: text
                .lines()
                .map(|line| (line.len() - line.trim_start().len()) as u16)
                .collect(),
            rows,
        }
    }

    #[test]
    fn status_reads_native_custom_and_wrapped_values_from_the_submitted_command() {
        let before = frame(DRAFT, 14, 1);
        for (card, expected) in [
            (CARD.to_owned(), "Read Only (never)"),
            (
                CARD.replace(
                    "Read Only (never)",
                    "Workspace (Ask for\n                       approval)",
                ),
                "Ask for approval",
            ),
            (
                CARD.replace("Read Only (never)", "custom-project (never)"),
                "custom-project (never)",
            ),
        ] {
            let after = frame(&format!("{card}\n› Ask Codex to do anything"), 14, 2);
            assert_eq!(
                after.codex_status_permission(&before).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn fullscreen_status_appends_after_history_above_the_pinned_composer() {
        let header = "  >_ OpenAI Codex (v0.173.0)\n     /tmp/example";
        let mut before = frame(&format!("{header}\n{DRAFT}"), 0, 274);
        before.screen_rows = vec![1, 2, 36, 37, 38, 39, 41];
        let mut after = frame(
            &format!("{header}\n{CARD}\n› Ask Codex to do anything"),
            2,
            284,
        );
        after.screen_rows[..2].copy_from_slice(&[1, 2]);
        assert_eq!(
            after.codex_status_permission(&before).as_deref(),
            Some("Read Only (never)")
        );

        let mut stale = before.clone();
        stale.rows[1] = "unrelated transcript".into();
        assert!(after.codex_status_permission(&stale).is_none());
    }

    #[test]
    fn status_rejects_previous_cards_drafts_and_misaligned_fields() {
        let document = format!("{CARD}\n› Ask Codex to do anything");
        let before = frame(&format!("{CARD}\n{DRAFT}"), 3, 12);
        assert!(frame(&document, 3, 14)
            .codex_status_permission(&before)
            .is_none());
        let before = frame(DRAFT, 3, 12);
        for invalid in [
            document.replace("  Permissions:", "     Permissions:"),
            document.replace("OpenAI Codex", "Example"),
            document.replace("01a23bd3-", "malformed-"),
            document.replace("/status\n", "› /status\n"),
        ] {
            assert!(frame(&invalid, 3, 14)
                .codex_status_permission(&before)
                .is_none());
        }
        assert!(frame(&document, 3, 12)
            .codex_status_permission(&before)
            .is_none());
        let mut after = frame(&document, 3, 14);
        after.input = 4;
        assert!(after.codex_status_permission(&before).is_none());
    }
}
