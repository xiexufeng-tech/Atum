//! Read the live Codex reasoning picker and Claude effort slider.
use super::{choice, marked, menu, numbered, Menu, NativeFrame, Provider};

pub(crate) struct EffortPage {
    pub menu: Menu,
    pub focus: usize,
    pub more: Option<usize>,
    pub more_selected: bool,
    pub session_only: bool,
    pub advanced: bool,
}

pub(super) fn effort_value(label: &str) -> Option<&'static str> {
    match label.to_ascii_lowercase().as_str() {
        "none" => Some("none"),
        "auto" => Some("auto"),
        "default" => Some("default"),
        "minimal" => Some("minimal"),
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "extra high" | "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        "ultra" => Some("ultra"),
        _ => None,
    }
}

impl NativeFrame {
    pub(super) fn claude_current_effort(&self) -> Option<&'static str> {
        for (index, row) in self.rows.iter().enumerate().rev() {
            if index + 8 >= self.rows.len() {
                if let Some((prefix, _)) = row.split_once(" · /effort") {
                    let mut words = prefix.split_whitespace().rev();
                    if let (Some(value), Some(glyph)) = (words.next(), words.next()) {
                        if glyph.chars().count() == 1 && !glyph.starts_with(char::is_alphanumeric) {
                            if let Some(value) = effort_value(value) {
                                return Some(value);
                            }
                        }
                    }
                }
            }
            let Some(result) = row.strip_prefix('⎿').map(str::trim) else {
                continue;
            };
            let Some(command) = index
                .checked_sub(1)
                .and_then(|i| self.rows[i].strip_prefix('❯'))
                .map(str::trim)
            else {
                continue;
            };
            match command.split_whitespace().next() {
                Some("/effort") => {
                    for prefix in [
                        "Set effort level to ",
                        "Current effort level: ",
                        "Effort level: ",
                        "Effort level set to ",
                        "Kept effort level as ",
                    ] {
                        if let Some(value) = result
                            .strip_prefix(prefix)
                            .and_then(|s| s.split([' ', ':']).next())
                            .and_then(effort_value)
                        {
                            return Some(value);
                        }
                    }
                }
                Some("/model") if result.starts_with("Set model to ") => return None,
                _ => {}
            }
        }
        None
    }

    pub fn effort_page(&self, provider: Provider, model: &str) -> Option<EffortPage> {
        match provider {
            Provider::Codex => self.codex_effort(model),
            Provider::Claude => self.claude_effort(),
            Provider::Antigravity => None,
        }
    }

    /// agy previews the focused model's effort. The caller must confirm that model is current.
    pub fn agy_selected_effort(&self) -> Option<String> {
        let track = self.rows.iter().rposition(|s| {
            s.strip_prefix("Effort ")
                .is_some_and(|track| track.trim_start().starts_with('◂'))
        })?;
        let row = &self.rows[track];
        if row.matches('◉').count() != 1 {
            return None;
        }
        let pointer =
            usize::from(*self.indents.get(track)?) + row.split_once('◉')?.0.chars().count();
        let labels = self.rows.get(track + 1)?;
        let offset = usize::from(*self.indents.get(track + 1)?);
        for (start, _) in labels.match_indices(|c: char| !c.is_whitespace()) {
            if start != 0 && !labels[..start].ends_with(char::is_whitespace) {
                continue;
            }
            let label = labels[start..].split_whitespace().next()?;
            let column = offset + labels[..start].chars().count();
            if (column..column + label.len()).contains(&pointer) {
                return effort_value(label).map(str::to_owned);
            }
        }
        None
    }

    fn codex_effort(&self, model: &str) -> Option<EffortPage> {
        let footer = self.rows.last()?;
        if !footer.split(" · ").any(|s| s == "esc back") {
            return None;
        }
        let title = format!("Select Reasoning Level for {model}");
        let header = self
            .rows
            .iter()
            .rposition(|s| s == &title || s == "Advanced Reasoning")?;
        let advanced = self.rows[header] == "Advanced Reasoning";
        let mut menu = menu(&title);
        let mut focus = None;
        let mut more = None;
        let mut more_selected = false;
        for line in &self.rows[header + 1..self.rows.len() - 1] {
            let Some((focused, text)) = numbered(line) else {
                continue;
            };
            let (label, description) = text
                .split_once("  ")
                .map_or((text, None), |(l, d)| (l, Some(d.trim())));
            if focused {
                focus = Some(menu.options.len());
            }
            if matches!(
                label.split(" (").next(),
                Some("More reasoning…" | "More reasoning...")
            ) {
                more = Some(menu.options.len());
                more_selected = label.contains("(current)");
                continue;
            }
            // The navigation entry follows all actual levels.
            if more.is_some() {
                return None;
            }
            let selected = label.contains("(current)");
            let label = label.split(" (").next()?.trim();
            let mut option = choice(label, selected, description);
            option.value = effort_value(label)?.into();
            menu.options.push(option);
        }
        if menu.options.is_empty() {
            return None;
        }
        menu.scope = Some("当前会话".into());
        Some(EffortPage {
            menu,
            focus: focus?,
            more,
            more_selected,
            advanced,
            session_only: footer.split(" · ").any(|s| s == "s session"),
        })
    }

    fn claude_effort(&self) -> Option<EffortPage> {
        let header = self.rows.iter().rposition(|s| s == "Effort")?;
        let faster = self.rows[header + 1..]
            .iter()
            .position(|s| s.starts_with("Faster") && s.contains("Smarter"))?
            + header
            + 1;
        let track = self.rows.get(faster + 1)?;
        let labels = self.rows.get(faster + 2)?;
        let track = track.split_whitespace().next()?;
        if !track.contains('▲') || !track.chars().all(|ch| ch == '─' || ch == '▲') {
            return None;
        }
        let pointer =
            usize::from(*self.indents.get(faster + 1)?) + track.split_once('▲')?.0.chars().count();
        let offset = usize::from(*self.indents.get(faster + 2)?);
        let mut menu = menu("Effort");
        menu.description = Some(
            "如果 Claude 需要重新读取已缓存的对话历史，下一次回复会更慢，也会消耗更多 token。"
                .into(),
        );
        let mut focus = None;
        for (start, _) in labels.match_indices(|ch: char| !ch.is_whitespace()) {
            if start > 0 && !labels[..start].ends_with(char::is_whitespace) {
                continue;
            }
            let label = labels[start..].split_whitespace().next()?;
            let Some(value) = effort_value(label) else {
                break;
            };
            let column = offset + labels[..start].chars().count();
            let selected = (column..column + label.len()).contains(&pointer);
            if selected {
                focus = Some(menu.options.len());
            }
            let mut option = choice(label, selected, None);
            option.value = value.into();
            menu.options.push(option);
        }
        let footer = self.rows[(faster + 3).max(self.rows.len().saturating_sub(3))..]
            .join(" ")
            .to_lowercase();
        if !footer.contains("confirm") || !footer.contains("cancel") {
            return None;
        }
        menu.scope = Some("当前会话".into());
        Some(EffortPage {
            menu,
            focus: focus?,
            more: None,
            more_selected: false,
            advanced: false,
            session_only: footer
                .split('·')
                .any(|s| s.trim() == "s for this session only"),
        })
    }

    /// Claude can ask to rebuild the prompt cache after the session-only key.
    pub fn claude_cache_confirmation(&self, requested: &str) -> bool {
        let Some(header) = self.rows.iter().rposition(|s| s == "Change effort level?") else {
            return false;
        };
        let body = &self.rows[header + 1..];
        let text = body.join(" ").to_ascii_lowercase();
        let is_cost_prompt = text.contains("your next response will be slower and use more tokens")
            && text.contains("this conversation is cached for the current effort level.")
            && text.contains("means the full history gets re-read.")
            && text.contains("no, go back")
            && text.contains("esc");
        is_cost_prompt
            && body.iter().any(|row| {
                let (focused, label) = numbered(row).unwrap_or_else(|| marked(row));
                focused
                    && label.strip_prefix("Yes, switch to ").and_then(effort_value)
                        == Some(requested)
            })
    }

    pub fn effort_dialog(&self, provider: Provider) -> bool {
        let tail = self.rows[self.rows.len().saturating_sub(3)..]
            .join(" ")
            .to_lowercase();
        match provider {
            Provider::Codex => {
                tail.contains("esc back")
                    && self.rows.iter().any(|s| {
                        s.starts_with("Select Reasoning Level for ") || s == "Advanced Reasoning"
                    })
            }
            Provider::Claude => {
                tail.contains("cancel")
                    && self
                        .rows
                        .iter()
                        .any(|s| s == "Effort" || s == "Change effort level?")
            }
            Provider::Antigravity => false,
        }
    }
}
