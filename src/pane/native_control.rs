//! Read the active native dialog. Only the current application screen is actionable.
mod effort;
mod status;
use super::{codex_question::Row, PaneRuntime};
use crate::api::schema::{
    AgentControlKind as Kind, AgentControlMenu as Menu, AgentControlOption as Choice,
    AgentControlState as State,
};
use crate::codex_transcript::ChatProvider as Provider;
use effort::effort_value;
use std::hash::{DefaultHasher, Hash, Hasher};

pub(crate) fn token(value: impl Hash) -> String {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[derive(Clone)]
pub(crate) struct NativeFrame {
    pub revision: u64,
    pub cursor_row: Option<usize>,
    pub input: u64,
    pub rows: Vec<String>,
    pub indents: Vec<u16>,
    pub screen_rows: Vec<usize>,
}

#[derive(Default)]
pub(crate) struct Memory {
    pub identity: String,
    pub startup_input: std::sync::Weak<std::sync::Mutex<Vec<u8>>>,
    pub observed: std::collections::HashMap<Kind, String>,
    pub recorded: std::collections::HashMap<Kind, String>,
    pub effort_read_only_model: Option<String>,
    pub offered: std::collections::HashMap<Kind, Menu>,
    frame: Option<NativeFrame>,
}

impl PaneRuntime {
    pub(crate) fn native_memory(&self, identity: &str) -> std::cell::RefMut<'_, Memory> {
        let mut memory = self.control_memory.borrow_mut();
        if memory.identity != identity {
            *memory = Memory {
                identity: identity.into(),
                ..Default::default()
            };
        }
        memory
    }

    pub(crate) fn native_binding_for(
        &self,
        provider: Provider,
        pid: u32,
        started: u64,
    ) -> Option<String> {
        self.codex_chat.binding_for_process(provider, pid, started)
    }
    pub(crate) fn native_binding(&self) -> Option<String> {
        self.codex_chat.current_binding()
    }

    pub(crate) fn native_frame(&self) -> Option<NativeFrame> {
        let _guard = self.content_write_lock.lock().ok()?;
        if let Some(mut frame) = self
            .control_memory
            .borrow()
            .frame
            .as_ref()
            .filter(|f| f.revision == self.content_seq())
            .cloned()
        {
            frame.input = self.control_input.get();
            return Some(frame);
        }
        let frame = self.read_native_frame(0)?;
        self.control_memory.borrow_mut().frame = Some(frame.clone());
        Some(frame)
    }

    pub(crate) fn native_status_frame(&self) -> Option<NativeFrame> {
        let _guard = self.content_write_lock.lock().ok()?;
        // On narrow terminals the top of the /status card scrolls off screen
        // before the command completes. The reader verifies its original row.
        self.read_native_frame(64)
    }

    fn read_native_frame(&self, history_rows: usize) -> Option<NativeFrame> {
        let core = self.terminal.ghostty.core.lock().ok()?;
        let term = &core.terminal;
        if term
            .mode_get(crate::ghostty::MODE_SYNCHRONIZED_OUTPUT)
            .ok()?
        {
            return None;
        }
        let start = term.scrollback_rows().ok()?;
        let end = start + usize::from(term.rows().ok()?);
        let cursor_y = term.cursor_y().ok().map(|y| start + usize::from(y));
        let mut cursor_row = None;
        let mut rows = Vec::new();
        let mut indents = Vec::new();
        let mut screen_rows = Vec::new();
        for y in start.saturating_sub(history_rows)..end {
            let row = Row::read(term, y)?;
            let text = row.text.replace('\u{a0}', " ");
            if !text.is_empty() {
                if history_rows != 0 {
                    screen_rows.push(y);
                }
                if cursor_y == Some(y) {
                    cursor_row = Some(rows.len());
                }
                indents.push(row.indent.unwrap_or(0));
                rows.push(text);
            }
        }
        Some(NativeFrame {
            revision: self.content_seq(),
            cursor_row,
            input: self.control_input.get(),
            rows,
            indents,
            screen_rows,
        })
    }

    pub(super) fn startup_input(&self) -> Option<std::sync::Arc<std::sync::Mutex<Vec<u8>>>> {
        let memory = self.control_memory.borrow();
        let queue = memory.startup_input.upgrade()?;
        (self.native_binding().as_deref() == Some(&memory.identity)).then_some(queue)
    }

    pub(crate) fn replay_native_input(
        &self,
        binding: &str,
        frame: &NativeFrame,
        bytes: bytes::Bytes,
    ) -> Result<(), &'static str> {
        self.write_on_native_frame(Some(binding), frame, || {
            self.try_send_immediate_bytes(bytes)
                .map_err(|_| "无法向原生终端发送输入")
        })
    }

    pub(crate) fn native_write(
        &self,
        binding: Option<&str>,
        frame: &NativeFrame,
        bytes: Vec<u8>,
    ) -> Result<(), &'static str> {
        self.write_on_native_frame(binding, frame, || {
            self.io
                .try_send_bytes(bytes.into())
                .map_err(|_| "无法向原生终端发送输入")
        })
    }

    fn write_on_native_frame(
        &self,
        binding: Option<&str>,
        frame: &NativeFrame,
        write: impl FnOnce() -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        let _guard = self.content_write_lock.lock().map_err(|_| "终端已关闭")?;
        if binding.is_some_and(|expected| self.native_binding().as_deref() != Some(expected)) {
            return Err("当前会话已切换");
        }
        if frame.revision != self.content_seq() || frame.input != self.control_input.get() {
            return Err("原生界面已变化，请重试");
        }
        write()
    }
}

pub(crate) struct Picker {
    pub menu: Menu,
    pub focus: usize,
    pub more_below: bool,
    pub more_above: bool,
}

fn marked(row: &str) -> (bool, &str) {
    for mark in ["› ", "❯ ", "> "] {
        if let Some(row) = row.strip_prefix(mark) {
            return (true, row.trim_start());
        }
    }
    (false, row)
}

fn codex_status_permission(status: &str) -> Option<&'static str> {
    // Codex lets users display the sandbox and approval mode independently
    // and in either order. A single badge cannot identify the native preset.
    let fields = status.split(" · ");
    let mut profiles = fields
        .clone()
        .filter(|field| matches!(*field, "Workspace" | "Read Only" | "Full Access"));
    let mut approvals =
        fields.filter(|field| matches!(*field, "Ask for approval" | "Approve for me" | "never"));
    let (profile, approval) = (profiles.next()?, approvals.next()?);
    if profiles.next().is_some() || approvals.next().is_some() {
        return None;
    }
    match (profile, approval) {
        ("Workspace", "Ask for approval") => Some("Ask for approval"),
        ("Workspace", "Approve for me") => Some("Approve for me"),
        ("Read Only", "Ask for approval" | "Approve for me") => Some("Read Only"),
        ("Full Access", "never") => Some("Full Access"),
        _ => None,
    }
}

fn numbered(row: &str) -> Option<(bool, &str)> {
    let (focus, row) = marked(row);
    let (num, label) = row.split_once(". ")?;
    num.parse::<u16>().ok()?;
    Some((focus, label.trim_start()))
}

fn menu(title: &str) -> Menu {
    Menu {
        token: String::new(),
        title: title.into(),
        scope: None,
        description: None,
        options: vec![],
    }
}

fn choice(label: &str, selected: bool, description: Option<&str>) -> Choice {
    Choice {
        value: label.into(),
        label: label.into(),
        selected,
        description: description.filter(|s| !s.is_empty()).map(str::to_owned),
    }
}

impl NativeFrame {
    pub fn picker(&self, provider: Provider, kind: Kind) -> Option<Picker> {
        let footer = self.rows.last()?.to_lowercase();
        let claude_clipped = provider == Provider::Claude
            && self.rows.last().is_some_and(|s| s.ends_with('↓'))
            && self
                .rows
                .windows(2)
                .any(|pair| pair[0].starts_with("▔▔▔") && pair[1] == "Select model")
            && self
                .rows
                .iter()
                .any(|s| s.starts_with("Switch between Claude models."));
        let header = match (provider, kind) {
            (Provider::Codex, Kind::Model)
                if footer.contains("esc back") || footer.contains("esc to") =>
            {
                &["Select Model and Effort", "Select Model"][..]
            }
            (Provider::Codex, Kind::Permission)
                if footer.contains("esc back") || footer.contains("esc to") =>
            {
                &[
                    "Update Model Permissions",
                    "Select Approval Mode",
                    "Update Permissions",
                ][..]
            }
            (Provider::Claude, Kind::Model)
                if claude_clipped
                    || (footer.contains("esc to cancel") && footer.contains("enter to set")) =>
            {
                &["Select model"][..]
            }
            (Provider::Antigravity, Kind::Model) => return self.agy_model(),
            _ => return None,
        };
        let index = self
            .rows
            .iter()
            .rposition(|s| header.contains(&s.as_str()))?;
        let mut picker = Picker {
            menu: menu(&self.rows[index]),
            focus: usize::MAX,
            more_below: false,
            more_above: false,
        };
        let mut in_options = false;
        let body_end = self.rows.len() - usize::from(!claude_clipped);
        for raw in &self.rows[index + 1..body_end] {
            let row = if claude_clipped {
                raw.trim_end_matches('↓').trim_end()
            } else {
                raw
            };
            if row == "↓" {
                picker.more_below = true;
                continue;
            }
            if row == "↑" {
                picker.more_above = true;
                continue;
            }
            // Codex assigns digit shortcuts to its first nine rows. Later rows keep
            // the same columns and have no number.
            let option = numbered(row).or_else(|| {
                let (focused, text) = marked(row);
                (provider == Provider::Codex && (focused || text.contains("  ")))
                    .then_some((focused, text))
            });
            if let Some((focus, line)) = option {
                in_options = true;
                let (label, desc) = line
                    .split_once("  ")
                    .map_or((line, None), |(l, d)| (l, Some(d.trim())));
                let selected = label.contains("(current)") || label.ends_with('✔');
                let label = label
                    .trim_end_matches('✔')
                    .trim_end()
                    .trim_end_matches("(current)")
                    .trim_end();
                if focus {
                    picker.focus = picker.menu.options.len();
                }
                let mut option = choice(label, selected, desc);
                if provider == Provider::Claude && label.starts_with("Default (") {
                    option.value = "default".into();
                }
                picker.menu.options.push(option);
            } else if in_options && !row.contains("effort") && !row.starts_with(['↑', '↓']) {
                if let Some(desc) = picker
                    .menu
                    .options
                    .last_mut()
                    .and_then(|c| c.description.as_mut())
                {
                    desc.push(' ');
                    desc.push_str(row);
                }
            }
        }
        if provider == Provider::Claude || (provider == Provider::Codex && kind == Kind::Model) {
            picker.menu.scope = Some(
                if provider == Provider::Claude && !footer.contains("session only") {
                    "当前会话及新会话默认模型"
                } else {
                    "当前会话"
                }
                .into(),
            );
        }
        (picker.focus < picker.menu.options.len()).then_some(picker)
    }

    fn agy_model(&self) -> Option<Picker> {
        let keyboard = self.rows.iter().rposition(|s| {
            s.starts_with("Keyboard:")
                && s.contains("Navigate")
                && s.contains("enter Select")
                && s.contains("esc Go Back")
        })?;
        if self.rows.len() - keyboard > 2 {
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

    pub fn state(&self, provider: Provider, identity: &str) -> State {
        let mut model = None;
        let mut permission = None;
        let mut effort = None;
        let bottom: Vec<_> = self.rows.iter().rev().take(3).collect();
        match provider {
            Provider::Antigravity => {
                if let Some(last) = self.rows.last() {
                    let segment = last.rsplit("  ").next().unwrap_or(last).trim();
                    if let Some((m, value)) = segment.rsplit_once(" · ") {
                        if !m.is_empty() && effort_value(value).is_some() {
                            effort = effort_value(value).map(str::to_owned);
                            model = Some(m.rsplit(" · ").next().unwrap_or(m).to_owned());
                        }
                    }
                }
                // The neutral mode has no badge. Only identify it on the idle footer.
                if let Some(footer) = bottom.iter().find(|s| s.starts_with("? for shortcuts")) {
                    permission = Some(
                        if footer.contains("plan ·") {
                            "plan"
                        } else if footer.contains("accept-edits ·") {
                            "accept-edits"
                        } else {
                            "auto"
                        }
                        .into(),
                    );
                }
            }
            Provider::Claude => {
                effort = self.claude_current_effort().map(str::to_owned);
                for row in &bottom {
                    let lower = row.to_lowercase();
                    for (marker, value) in [
                        ("auto mode on", "auto"),
                        ("manual mode on", "manual"),
                        ("accept edits on", "acceptEdits"),
                        ("plan mode on", "plan"),
                        ("bypass permissions on", "bypassPermissions"),
                    ] {
                        if lower.contains(marker) {
                            permission = Some(value.into());
                            break;
                        }
                    }
                }
                model = self
                    .rows
                    .windows(2)
                    .rev()
                    .find_map(|rows| {
                        let previous = rows[0].trim_start_matches('❯').trim();
                        if previous != "/model" && !previous.starts_with("/model ") {
                            return None;
                        }
                        let result = rows[1].strip_prefix('⎿')?.trim();
                        let value = result
                            .strip_prefix("Set model to ")
                            .or_else(|| result.strip_prefix("Kept model as "))?;
                        Some(value.trim_end_matches(" for this session only").to_owned())
                    })
                    .or_else(|| {
                        self.rows.iter().rev().find_map(|s| {
                            s.strip_prefix("▝▜██████▀")
                                .and_then(|s| s.split_once(" · "))
                                .map(|(m, _)| m.trim().into())
                        })
                    });
            }
            Provider::Codex => {
                if let Some(prompt) = self.rows.iter().rposition(|s| {
                    s.starts_with("› ") || s.starts_with("» ") || s == "›" || s == "»"
                }) {
                    if self.cursor_row == Some(prompt) && self.rows.len() <= prompt + 3 {
                        permission = self
                            .rows
                            .get(prompt + 1)
                            .and_then(|line| codex_status_permission(line))
                            .map(str::to_owned);
                    }
                    model = self.rows[prompt + 1..].iter().take(2).find_map(|line| {
                        let (left, directory) = line.split_once(" · ")?;
                        if directory.is_empty() || left.starts_with(['←', '›']) {
                            return None;
                        }
                        let left = left
                            .strip_suffix(" fast")
                            .or_else(|| left.strip_suffix(" ultrafast"))
                            .unwrap_or(left);
                        let (name, value) = left.rsplit_once(' ')?;
                        effort = Some(effort_value(value)?.into());
                        Some(name.to_owned())
                    });
                }
            }
        }
        State {
            provider: match provider {
                Provider::Codex => "codex",
                Provider::Claude => "claude",
                Provider::Antigravity => "agy",
            }
            .into(),
            model,
            permission,
            effort,
            effort_supported: true,
            effort_read_only_reason: (provider == Provider::Antigravity)
                .then(|| "此 Agent 在运行中切换会修改默认设置".into()),
            menu: None,
            approval: self.approval(provider, identity).map(|p| p.menu),
        }
    }

    // This modal is centered over the composer. Rows outside its rectangular
    // surface can still contain the previous prompt, footer and conversation.
    fn full_access_overlay(&self, identity: &str) -> Option<Picker> {
        use unicode_width::UnicodeWidthStr;
        let title = "Enable full access?";
        let h = self.rows.iter().rposition(|s| s.contains(title))?;
        let column = |y: usize, literal: &str| -> Option<usize> {
            let prefix = self.rows[y].split_once(literal)?.0;
            Some(usize::from(*self.indents.get(y)?) + prefix.width())
        };
        let left = column(h, title)?;
        let footer = "enter select · esc back";
        let end = (h + 1..self.rows.len()).find(|&i| column(i, footer) == Some(left))?;
        let confirm = "1. Yes, continue anyway";
        let cancel = "2. Cancel";
        let yes = (h + 1..end).find(|&i| column(i, confirm) == Some(left))?;
        let no = (yes + 1..end).find(|&i| column(i, cancel) == Some(left))?;
        if !self.rows[yes].contains("Apply full access for this session")
            || !self.rows[no].contains("Go back without enabling full access")
        {
            return None;
        }
        let focus = match (
            self.rows[yes].contains("› 1. Yes, continue anyway"),
            self.rows[no].contains("› 2. Cancel"),
        ) {
            (true, false) => 0,
            (false, true) => 1,
            _ => return None,
        };
        let mut body = Vec::new();
        for i in h..yes {
            let mut col = usize::from(self.indents[i]);
            let mut fragment = String::new();
            for ch in self.rows[i].chars() {
                if col >= left {
                    fragment.push(ch);
                }
                col += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            }
            if !fragment.trim().is_empty() {
                body.push(fragment.trim().to_owned())
            }
        }
        let description = body.join("\n");
        if !description.contains("with full access") {
            return None;
        }
        let mut m = menu(title);
        m.token = token((identity, self.revision, self.input, &description));
        m.description = Some(description);
        m.scope = Some("当前会话".into());
        m.options = vec![
            choice(
                "Yes, continue anyway",
                false,
                Some("Apply full access for this session"),
            ),
            choice(
                "Cancel",
                false,
                Some("Go back without enabling full access"),
            ),
        ];
        Some(Picker {
            menu: m,
            focus,
            more_above: false,
            more_below: false,
        })
    }
    pub fn approval(&self, provider: Provider, identity: &str) -> Option<Picker> {
        if provider == Provider::Codex {
            if let Some(overlay) = self.full_access_overlay(identity) {
                return Some(overlay);
            }
        }
        let last = self.rows.last()?;
        let boundary = self.rows.len().saturating_sub(2);
        let footer = self.rows[boundary..].join(" ").to_lowercase();
        let title = match provider {
            Provider::Codex
                if last.eq_ignore_ascii_case("press enter to confirm or esc to cancel")
                    || last.eq_ignore_ascii_case("enter confirm · esc cancel")
                    || last.eq_ignore_ascii_case("enter select · esc back") =>
            {
                self.rows.iter().rposition(|s| {
                    let l = s.to_lowercase();
                    l == "allow command?"
                        || l.starts_with("would you like to run ")
                        || l.starts_with("would you like to make the following edits")
                        || l.starts_with("would you like to allow ")
                })?
            }
            Provider::Claude
                if footer.contains("esc to cancel") || footer.contains("tab to amend") =>
            {
                self.rows.iter().rposition(|s| {
                    s == "Do you want to proceed?"
                        || s.starts_with("Do you want to allow ")
                        || (s.ends_with('?')
                            && [
                                "Do you want to create ",
                                "Do you want to edit ",
                                "Do you want to update ",
                                "Do you want to overwrite ",
                                "Do you want to delete ",
                                "Do you want to make this edit",
                            ]
                            .iter()
                            .any(|prefix| s.starts_with(prefix)))
                })?
            }
            Provider::Antigravity
                if last.starts_with("esc to cancel") && footer.contains("tab amend") =>
            {
                self.rows.iter().rposition(|s| {
                    s.to_lowercase().contains("requesting permission for:")
                        || s.ends_with("needs tool confirmation")
                        || s == "Allow calling this tool?"
                        || s == "Do you want to proceed?"
                })?
            }
            _ => return None,
        };
        let mut result = Picker {
            menu: menu(&self.rows[title]),
            focus: usize::MAX,
            more_above: false,
            more_below: false,
        };
        let mut first = None;
        for (index, row) in self.rows.iter().enumerate().skip(title + 1) {
            let (focus, label) = numbered(row).unwrap_or_else(|| marked(row));
            let l = label.to_lowercase();
            if !(l == "yes"
                || l.starts_with("yes,")
                || l == "cancel"
                || l.starts_with("cancel  ")
                || l == "no"
                || l.starts_with("no,")
                || l.starts_with("allow ")
                || l.starts_with("always allow")
                || l.starts_with("deny")
                || l.starts_with("reject"))
            {
                // A narrow terminal wraps policy scope and command prefixes.
                if let Some(previous) = result.menu.options.last_mut() {
                    let footer = row.to_lowercase();
                    if index < self.rows.len() - 1
                        && !footer.contains("to cancel")
                        && !footer.contains("navigate")
                        && !footer.contains("enter select")
                        && !row.starts_with(['─', '▔', '╌'])
                    {
                        previous.label.push(' ');
                        previous.label.push_str(row);
                        previous.value = previous.label.clone();
                    }
                }
                continue;
            }
            first.get_or_insert(index);
            if focus {
                result.focus = result.menu.options.len()
            }
            let (label, desc) = label
                .split_once("  ")
                .map_or((label, None), |(l, d)| (l, Some(d.trim())));
            result.menu.options.push(choice(label, false, desc));
        }
        if result.menu.options.len() < 2 || result.focus == usize::MAX {
            return None;
        }
        let context_start = if provider == Provider::Claude || provider == Provider::Antigravity {
            self.rows[..title]
                .iter()
                .rposition(|r| r.starts_with("───") || r.starts_with("▔▔▔") || r.starts_with("╌╌╌"))
                .map_or(title, |i| i + 1)
        } else {
            title
        };
        let context = self.rows[context_start..first?].join("\n");
        result.menu.description = Some(context.clone());
        result.menu.token = token((identity, self.revision, self.input, context));
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(text: &str) -> NativeFrame {
        NativeFrame {
            screen_rows: (0..text.lines().count()).collect(),
            revision: 2,
            cursor_row: None,
            input: 0,
            indents: text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| line.len().saturating_sub(line.trim_start().len()) as u16)
                .collect(),
            rows: text
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_keys_wait_for_the_same_session_and_stable_frame() {
        use bytes::Bytes;
        use std::sync::{Arc, Mutex};
        let (runtime, mut pty) = PaneRuntime::test_with_channel(80, 24);
        let pid = std::process::id();
        let dirty = Arc::new(crate::render_signal::RenderSignal::new());
        let wake = Arc::new(tokio::sync::Notify::new());
        let observe = |process| {
            runtime
                .codex_chat
                .observe(pid, process, &dirty, &wake, &runtime.content_seq)
        };
        observe(Some((Provider::Codex, pid)));
        let binding = runtime.native_binding().unwrap();
        let queue = Arc::new(Mutex::new(Vec::new()));
        runtime.native_memory(&binding).startup_input = Arc::downgrade(&queue);
        runtime
            .try_send_bytes(Bytes::from_static(b"hello"))
            .unwrap();
        runtime.try_send_bytes(Bytes::from_static(b"\r")).unwrap();
        assert!(pty.try_recv().is_err());
        let keys = Bytes::copy_from_slice(&queue.lock().unwrap());
        assert_eq!(&keys[..], b"hello\r");
        let mut stale = runtime.native_frame().unwrap();
        stale.revision = stale.revision.wrapping_add(1);
        assert!(runtime
            .replay_native_input(&binding, &stale, keys.clone())
            .is_err());
        assert!(pty.try_recv().is_err());
        runtime
            .replay_native_input(&binding, &runtime.native_frame().unwrap(), keys.clone())
            .unwrap();
        assert_eq!(pty.try_recv().unwrap(), keys);
        observe(None);
        assert!(runtime.startup_input().is_none());
        assert!(runtime
            .replay_native_input(&binding, &runtime.native_frame().unwrap(), keys)
            .is_err());
        assert!(pty.try_recv().is_err());
        drop(queue);
        runtime.try_send_bytes(Bytes::from_static(b"new")).unwrap();
        assert_eq!(&pty.try_recv().unwrap()[..], b"new");
    }

    #[test]
    fn codex_catalog_keeps_unnumbered_rows_after_nine() {
        let menu=frame("Select Model and Effort\n↑\n9. GPT-5.6-Terra  Model description\n›     GPT-5.6-Luna  Lighter model\n↓\nenter select · esc back").picker(Provider::Codex,Kind::Model).unwrap();
        assert_eq!(menu.focus, 1);
        assert_eq!(menu.menu.options[1].value, "GPT-5.6-Luna");
        assert!(menu.more_above && menu.more_below);
    }

    #[test]
    fn narrow_claude_model_menu_keeps_final_row_and_declares_default_scope() {
        let screen=frame("▔▔▔▔▔\nSelect model\nSwitch between Claude models. Your pick\nbecomes the default for new sessions. For\nother or older models, use --model.\n1. Default (recommende…  Use the\n default model\n❯ 2. Sonnet ✔              Sonnet 5.5 ·\n3. Haiku                 Haiku 5.5 ·    ↓");
        let p = screen.picker(Provider::Claude, Kind::Model).unwrap();
        assert_eq!(p.menu.options.len(), 3);
        assert!(p.menu.options[1].selected);
        assert_eq!(p.menu.options[0].value, "default");
        assert_eq!(p.menu.options[2].value, "Haiku");
        assert!(p.menu.scope.unwrap().contains("新会话"));
    }

    #[test]
    fn codex_effort_uses_the_current_model_and_reads_advanced_levels() {
        let main = frame("Select Reasoning Level for GPT-6.2-Astra\n1. Low (default)  Fast\n2. Medium  Balanced\n3. High  Thorough\n4. Extra high  Deep\n› 5. More reasoning… (current)  Max and Ultra consume usage limits faster\nenter select · esc back");
        let page = main.effort_page(Provider::Codex, "GPT-6.2-Astra").unwrap();
        assert_eq!(page.more, Some(page.focus));
        assert_eq!(page.menu.options[3].value, "xhigh");
        assert!(main.effort_page(Provider::Codex, "GPT-6.2-Sol").is_none());
        let advanced = frame("Advanced Reasoning\n⚠ Consumes usage limits faster\n1. Max  For difficult problems\n› 2. Ultra (current)  For demanding work\nenter default · s session · esc back");
        let page = advanced
            .effort_page(Provider::Codex, "GPT-6.2-Astra")
            .unwrap();
        assert!(page.advanced && page.session_only && page.menu.options[1].selected);
        let idle = frame("» Ask Codex to do anything\ngpt-6.2-astra ultra fast · /tmp");
        let state = idle.state(Provider::Codex, "a");
        assert_eq!(state.model.as_deref(), Some("gpt-6.2-astra"));
        assert_eq!(state.effort.as_deref(), Some("ultra"));
    }

    #[test]
    fn codex_status_permission_needs_both_native_badges_in_the_composer_footer() {
        for (status, expected) in [
            (
                "GPT-6.2-Astra high fast · Workspace · Ask for approval",
                Some("Ask for approval"),
            ),
            ("Workspace · Approve for me", Some("Approve for me")),
            ("Ask for approval · Read Only", Some("Read Only")),
            ("never · Full Access", Some("Full Access")),
            ("Workspace", None),
            ("Full Access · Ask for approval", None),
            ("Workspace · Read Only · Ask for approval", None),
        ] {
            let mut frame = frame(&format!(
                "› Ask Codex to do anything\n{status}\n← for agents · ? for shortcuts"
            ));
            frame.cursor_row = Some(0);
            assert_eq!(
                frame.state(Provider::Codex, "a").permission.as_deref(),
                expected
            );
        }
        let mut frame = frame("› earlier request\nWorkspace · Ask for approval");
        frame.cursor_row = Some(1);
        assert!(frame.state(Provider::Codex, "a").permission.is_none());
    }

    #[test]
    fn claude_passive_effort_uses_the_native_badge_or_latest_command_result() {
        let start = frame("◐ medium · /effort\n─────\n❯\n─────");
        assert_eq!(
            start.state(Provider::Claude, "a").effort.as_deref(),
            Some("medium")
        );
        let updated=frame("❯ /effort\n⎿  Set effort level to High (this session only): Longer thinking\n─────\n❯\n─────");
        assert_eq!(updated.claude_current_effort(), Some("high"));
    }

    #[test]
    fn claude_cache_confirmation_requires_the_requested_level_and_cost_notice() {
        let screen = "Change effort level?\nYour next response will be slower and use more tokens\nThis conversation is cached for the current effort level. Switching to\nHigh means the full history gets re-read.\n❯ 1. Yes, switch to High\n2. No, go back\nEnter to confirm · Esc to cancel";
        assert!(frame(screen).claude_cache_confirmation("high"));
        assert!(!frame(screen).claude_cache_confirmation("low"));
        assert!(!frame(&screen.replace(
            "Your next response will be slower and use more tokens",
            "A PreModelSwitch hook asked you to confirm"
        ))
        .claude_cache_confirmation("high"));
    }

    #[test]
    fn claude_effort_slider_reads_only_visible_levels_and_the_session_key() {
        let text = "Effort\n   Faster                 Smarter\n   ──────────▲─────────────      Ultracode  off\n   low     medium     high       tab toggle\nHigher effort levels are capped by your settings or organization.\n←/→ to adjust · Enter to confirm · s for this session only · Esc to cancel";
        let page = frame(text).effort_page(Provider::Claude, "Opus").unwrap();
        assert_eq!(
            page.menu
                .options
                .iter()
                .map(|c| c.value.as_str())
                .collect::<Vec<_>>(),
            ["low", "medium", "high"]
        );
        assert_eq!(page.focus, 1);
        assert!(page.menu.options[1].selected && page.session_only);
        assert!(
            !frame(&text.replace("s for this session only · ", ""))
                .effort_page(Provider::Claude, "Opus")
                .unwrap()
                .session_only
        );
        assert!(frame(&text.replace('▲', "─"))
            .effort_page(Provider::Claude, "Opus")
            .is_none());
    }

    #[test]
    fn native_approvals_keep_target_and_each_persistent_scope() {
        let cases=[
            (Provider::Codex,"Would you like to run the following command?\n$ pwd\n› 1. Yes, proceed (y)\n2. Yes, and don't ask again for commands that start with pwd (p)\n3. No, and tell Codex what to do differently (esc)\nPress enter to confirm or esc to cancel","pwd",3),
            (Provider::Claude,"╌╌╌\nDo you want to overwrite example.txt?\n❯ 1. Yes\n2. Yes, and switch to accept edits for this session\n3. No\nEsc to cancel · Tab to amend","example.txt",3),
            (Provider::Antigravity,"Requesting permission for:\npwd\nRun this command?\n> 1. Yes, run command\n2. Yes, and always allow in this conversation for pwd\n3. Yes, and always allow for pwd (Persist to settings.json)\n4. No, cancel\n↑/↓ Navigate · tab Amend · ctrl+g edit/expand command\nesc to cancel      Gemini 3.1 Pro · low","pwd",4),
            (Provider::Codex,"  Enable full access?\n  When Codex runs with full access, it can edit any file.\n  Exercise caution when enabling full access.\n› 1. Yes, continue anyway  Apply full access for this session\n  2. Cancel                Go back without enabling full access\n  enter select · esc back","Enable full access?",2),
        ];
        for (provider, text, target, count) in cases {
            let mut s = frame(text);
            let m = s
                .approval(provider, "first")
                .unwrap_or_else(|| panic!("missing approval for {provider:?}: {target}"))
                .menu;
            assert_eq!(m.options.len(), count);
            assert!(m.description.unwrap().contains(target));
            assert_eq!(
                m.options
                    .iter()
                    .map(|o| &o.value)
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                count
            );
            assert_ne!(
                s.approval(provider, "other session").unwrap().menu.token,
                m.token
            );
            s.input += 1;
            assert_ne!(s.approval(provider, "first").unwrap().menu.token, m.token);
            s.rows.push("? for shortcuts".into());
            s.rows.push("new input".into());
            if target != "Enable full access?" {
                assert!(s.approval(provider, "first").is_none());
            }
        }
    }

    #[test]
    fn centered_full_access_card_can_overlay_a_visible_composer() {
        let mut frame=frame("OpenAI Codex\n       Enable full access?\n       When Codex runs with full access, it can edit any file on your\n       computer and run commands with network, without your approval.\n     › 1. Yes, continue anyway  Apply full access for this session\n       2. Cancel                Go back without enabling full access\n       enter select · esc back\n› Ask Codex to do anything\nlocal-model default · /tmp/project");
        let p = frame.approval(Provider::Codex, "s").unwrap();
        assert_eq!(p.focus, 0);
        assert_eq!(p.menu.options.len(), 2);
        assert!(!p.menu.description.unwrap().contains("Ask Codex"));
        frame.indents[6] = 0;
        assert!(frame.approval(Provider::Codex, "s").is_none());
    }

    #[test]
    fn agy_mode_and_model_come_from_separate_footer_fields() {
        for (badge, mode) in [
            ("", "auto"),
            ("accept-edits · ", "accept-edits"),
            ("plan · ", "plan"),
        ] {
            let state = frame(&format!(
                ">\n────\n? for shortcuts      {badge}Gemini 3.1 Pro · low"
            ))
            .state(Provider::Antigravity, "a");
            assert_eq!(state.model.as_deref(), Some("Gemini 3.1 Pro"));
            assert_eq!(state.permission.as_deref(), Some(mode));
            assert_eq!(state.effort.as_deref(), Some("low"));
            assert!(state.effort_read_only_reason.is_some());
        }
    }
}
