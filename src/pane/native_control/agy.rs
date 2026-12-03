//! Read agy's startup banner and current model picker from the visible terminal.
use super::{choice, effort_value, marked, menu, Kind, Memory, NativeFrame, Picker, State};
use unicode_width::UnicodeWidthStr;

impl NativeFrame {
    pub(crate) fn agy_footer_model(&self) -> Option<(&str, &'static str)> {
        let row = self.rows.last()?;
        let status = row
            .strip_prefix("? for shortcuts")
            .or_else(|| row.strip_prefix("esc to cancel"))
            .unwrap_or(row);
        let segment = status.rsplit("  ").next()?.trim();
        let (model, level) = segment.rsplit_once(" · ")?;
        let model = model.rsplit(" · ").next()?;
        if model.is_empty() {
            return None;
        }
        Some((model, effort_value(level)?))
    }

    /// The banner is a startup snapshot. A current footer or an observed model wins.
    pub(crate) fn seed_agy_startup(&self, state: &mut State, memory: &Memory) {
        if state.model.is_some() || memory.observed.contains_key(&Kind::Model) {
            return;
        }
        let Some((model, effort)) = self.agy_startup_banner() else {
            return;
        };
        state.model = Some(model.to_owned());
        state.effort = effort.map(str::to_owned);
    }

    fn agy_startup_banner(&self) -> Option<(&str, Option<&'static str>)> {
        let prompt = self.cursor_row?;
        if !self.rows.get(prompt)?.starts_with('>')
            || !self.rows.get(prompt + 2)?.starts_with("? for shortcuts")
            || self.rows.len() != prompt + 3
        {
            return None;
        }
        let divider = self.rows.get(prompt.checked_sub(1)?)?;
        if !divider.starts_with("───")
            || !divider.chars().all(|ch| ch == '─')
            || self.rows.get(prompt + 1)? != divider
        {
            return None;
        }
        let header = self.rows[..prompt - 1].iter().rposition(|row| {
            let title = row.strip_prefix("▄▀▀▄").unwrap_or(row).trim_start();
            title
                .strip_prefix("Antigravity CLI ")
                .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()))
        })?;
        let wide = self.rows[header].starts_with("▄▀▀▄");
        let model_line = self.rows.get(header + 2)?;
        let model = if wide {
            if !self.rows.get(header + 1)?.starts_with("▀▀▀▀▀▀ ") {
                return None;
            }
            model_line.strip_prefix("▀▀▀▀▀▀▀▀ ")?.trim_start()
        } else {
            // In the stacked layout the five-line logo sits above the version.
            if self.rows.get(header.checked_sub(1)?)? != "▄▀▀      ▀▀▄" {
                return None;
            }
            model_line
        };
        // A transcript or a completed /model command below the banner makes it stale.
        let end = header + if wide { 5 } else { 4 };
        if end != prompt - 1
            || model.is_empty()
            || usize::from(*self.indents.get(header + 2)?) + model_line.width() >= divider.width()
        {
            return None;
        }
        if let Some((name, level)) = model.strip_suffix(')').and_then(|s| s.rsplit_once(" (")) {
            if let Some(effort) = effort_value(level) {
                return Some((name, Some(effort)));
            }
        }
        Some((model, None))
    }

    pub(super) fn agy_model(&self) -> Option<Picker> {
        let keyboard = self
            .rows
            .iter()
            .rposition(|row| row.starts_with("Keyboard:"))?;
        // agy wraps its keyboard hints at spaces. One status row can follow them.
        let end = self.rows[keyboard..]
            .iter()
            .take(5)
            .position(|row| row.ends_with("Go Back"))?
            + keyboard;
        if self.rows.len() > end + 2 {
            return None;
        }
        let hints: Vec<_> = self.rows[keyboard..=end]
            .iter()
            .flat_map(|r| r.split_whitespace())
            .collect();
        if !hints.starts_with(&["Keyboard:", "↑/↓", "Navigate"])
            || !hints.ends_with(&["enter", "Select", "esc", "Go", "Back"])
        {
            return None;
        }
        let header = self.rows[..keyboard]
            .iter()
            .rposition(|s| s == "Switch Model")?;
        let start = self.rows[header + 1..keyboard]
            .iter()
            .position(|s| s.starts_with("───"))?
            + header
            + 2;
        let mut result = Picker {
            menu: menu("Switch Model"),
            focus: usize::MAX,
            more_above: false,
            more_below: false,
        };
        for line in &self.rows[start..keyboard] {
            if line.starts_with("Effort ") {
                break;
            }
            let (focused, label) = marked(line);
            let label = label.trim();
            if label.is_empty() || label.starts_with(['↑', '↓']) {
                continue;
            }
            let (label, desc) = label
                .split_once("  ")
                .map_or((label, None), |(l, d)| (l, Some(d.trim())));
            if focused {
                result.focus = result.menu.options.len()
            }
            result.menu.options.push(choice(
                label,
                desc.is_some_and(|d| d.starts_with("(current")),
                desc,
            ));
        }
        result.menu.scope = Some("当前会话及新会话默认模型".into());
        (result.focus < result.menu.options.len()).then_some(result)
    }
}
