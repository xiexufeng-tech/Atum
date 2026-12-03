//! Read the current selection on a newly bound agent's native screen.
use super::{
    current, identity, phase_command, prompt_text, remember_state, App, Kind, Menu, NativeFrame,
    Provider,
};
use crate::detect::AgentState;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Slash,
    Picker,
    Levels,
    Advanced,
    Status,
    Close,
}

#[derive(Clone)]
pub(super) struct Probe {
    provider: Provider,
    binding: String,
    kind: Kind,
    command: &'static str,
    input: u64,
    queued_input: Arc<Mutex<Vec<u8>>>,
    previous: u64,
    deadline: Instant,
    phase: Phase,
    model: Option<String>,
    value: Option<String>,
    closed: Option<String>,
    read_status: bool,
    status_before: Option<NativeFrame>,
}

// Only the command at the live cursor belongs to the probe. History can contain
// both a previous slash command and an earlier copy of its completion list.
fn draft(frame: &NativeFrame, provider: Provider, cmd: &str) -> Option<usize> {
    let row = frame.cursor_row?;
    (frame.indents.get(row) == Some(&0) && prompt_text(frame.rows.get(row)?, provider) == Some(cmd))
        .then_some(row)
}

fn completion(frame: &NativeFrame, provider: Provider, cmd: &str) -> bool {
    let Some(row) = draft(frame, provider, cmd) else {
        return false;
    };
    let suggested = |s: &str| {
        prompt_text(s, provider)
            .and_then(|s| s.strip_prefix(cmd))
            .is_some_and(|text| text.starts_with("  ") && !text.trim().is_empty())
    };
    let rule = |s: &str| s.starts_with("───") && s.chars().all(|ch| ch == '─');
    let above = |end: usize| {
        for index in (0..end).rev().take(16) {
            let s = &frame.rows[index];
            if prompt_text(s, provider).is_some() {
                return suggested(s);
            }
            // Narrow popups wrap descriptions beneath their option's text column.
            if !s.starts_with('/') && !frame.indents.get(index).is_some_and(|indent| *indent >= 4) {
                return false;
            }
        }
        false
    };
    match provider {
        Provider::Codex => above(row),
        Provider::Claude => row >= 2 && rule(&frame.rows[row - 1]) && above(row - 1),
        Provider::Antigravity => {
            frame.rows.get(row + 1).is_some_and(|s| rule(s))
                && frame.rows.get(row + 2).is_some_and(|s| suggested(s))
                && frame.rows.get(row + 3).is_some_and(|s| {
                    // agy clips this hint to the pane width, including the final Tab label.
                    s.starts_with("↑/↓ Navigate · enter Select")
                        && "↑/↓ Navigate · enter Select · tab Complete".starts_with(s)
                })
        }
    }
}

fn selected(menu: &Menu) -> Option<(usize, &crate::api::schema::AgentControlOption)> {
    let mut marks = menu.options.iter().enumerate().filter(|(_, c)| c.selected);
    let current = marks.next()?;
    marks.next().is_none().then_some(current)
}

impl Probe {
    fn picker_kind(&self) -> Kind {
        if self.kind == Kind::Permission {
            Kind::Permission
        } else {
            Kind::Model
        }
    }

    fn close(&mut self, title: String) -> Option<Vec<u8>> {
        self.phase = Phase::Close;
        // A redraw can repeat the previous page before it processes Escape.
        if self.closed.as_ref() == Some(&title) {
            return None;
        }
        self.closed = Some(title);
        Some(vec![27])
    }

    fn next_keys(&mut self, frame: &NativeFrame, expired: bool) -> Option<Vec<u8>> {
        if self.phase == Phase::Slash {
            if expired {
                draft(frame, self.provider, self.command)?;
                self.phase = Phase::Close;
                self.closed = Some(self.command.into());
                return Some(vec![0x15]);
            }
            if !completion(frame, self.provider, self.command) {
                return None;
            }
            self.phase = if self.command == "/status" {
                Phase::Status
            } else if self.provider == Provider::Claude && self.kind == Kind::Effort {
                Phase::Levels
            } else {
                Phase::Picker
            };
            return Some(vec![b'\r']);
        }
        if expired {
            self.phase = Phase::Close;
        }
        if let Some(picker) = frame.picker(self.provider, self.picker_kind()) {
            let title = picker.menu.title.clone();
            if self.phase == Phase::Picker {
                if let Some((index, option)) = selected(&picker.menu) {
                    if self.kind == Kind::Effort {
                        self.model = Some(option.value.clone());
                        // Only the current model may be opened to read its reasoning level.
                        if self.provider == Provider::Codex
                            && title == "Select Model and Effort"
                            && index == picker.focus
                        {
                            self.phase = Phase::Levels;
                            return Some(vec![b'\r']);
                        }
                        if self.provider == Provider::Antigravity && index == picker.focus {
                            // The pointer can be outside the visible track on a narrow pane.
                            self.value = frame
                                .agy_footer_model()
                                .filter(|(model, _)| *model == option.value)
                                .map(|(_, level)| level.to_owned())
                                .or_else(|| frame.agy_selected_effort());
                        }
                    } else {
                        self.value = Some(option.value.clone());
                    }
                }
                self.read_status = self.provider == Provider::Codex
                    && self.kind == Kind::Permission
                    && self.value.is_none();
                return self.close(title);
            }
            if self.phase == Phase::Close {
                return self.close(title);
            }
        }
        if self.kind == Kind::Effort && frame.effort_dialog(self.provider) {
            let title = frame
                .rows
                .iter()
                .rev()
                .find(|s| {
                    *s == "Effort"
                        || *s == "Change effort level?"
                        || *s == "Advanced Reasoning"
                        || s.starts_with("Select Reasoning Level for ")
                })?
                .clone();
            if title == "Change effort level?"
                || title
                    .strip_prefix("Select Reasoning Level for ")
                    .is_some_and(|name| self.model.as_deref() != Some(name))
            {
                return None;
            }
            if self.phase == Phase::Levels || self.phase == Phase::Advanced {
                if let Some(page) =
                    frame.effort_page(self.provider, self.model.as_deref().unwrap_or(""))
                {
                    if self.phase == Phase::Advanced && !page.advanced {
                        return None;
                    }
                    if let Some((_, option)) = selected(&page.menu) {
                        self.value = Some(option.value.clone());
                    } else if page.more_selected && page.more == Some(page.focus) {
                        self.phase = Phase::Advanced;
                        // The marked navigation row opens the advanced page without selecting a level.
                        return Some(vec![b'\r']);
                    }
                }
                return self.close(title);
            }
            if self.phase == Phase::Close {
                return self.close(title);
            }
        }
        None
    }
}

impl App {
    pub(crate) fn startup_probe_pending(&self, key: &str, binding: &str) -> bool {
        self.native_control
            .probes
            .get(key)
            .is_some_and(|p| p.binding == binding)
    }

    pub(crate) fn start_native_settings_probe(
        &mut self,
        key: &str,
        binding: &str,
        kind: Kind,
    ) -> bool {
        if self.control_pending(key) {
            return false;
        }
        let provider = Provider::from_binding(binding);
        if kind == Kind::Permission && provider != Provider::Codex {
            return false;
        }
        let Ok(target) = self.resolve_terminal_target(key) else {
            return false;
        };
        let Some(runtime) = self.lookup_runtime_sender(target.ws_idx, target.pane_id) else {
            return false;
        };
        let Some(terminal) = self.state.terminals.get(key) else {
            return false;
        };
        let Some(native) = runtime.agent_inspection() else {
            return false;
        };
        let Some(frame) = runtime.native_frame() else {
            return false;
        };
        if provider == Provider::Codex
            && !native.codex_thread_started
            && !frame
                .rows
                .last()
                .is_some_and(|line| super::super::agents::codex_thread_footer(line))
        {
            return false;
        }
        if terminal.managed_agent_launch_pending()
            || terminal.has_pending_prompt(&native)
            || matches!(terminal.state, AgentState::Working | AgentState::Blocked)
            || native.busy
            || native.question.is_some()
            || identity(runtime, provider).as_deref() != Some(binding)
            || !runtime.chat_composer_empty(provider)
        {
            return false;
        }
        let state = self.chat_control_state(runtime, provider, false);
        if state.approval.is_some() || current(&state, kind).is_some() {
            return false;
        }
        let command = if kind == Kind::Effort && provider != Provider::Claude {
            "/model"
        } else {
            phase_command(kind)
        };
        if runtime
            .native_write(Some(binding), &frame, command.as_bytes().to_vec())
            .is_err()
        {
            return false;
        }
        let queued_input = Arc::new(Mutex::new(Vec::new()));
        runtime.native_memory(binding).startup_input = Arc::downgrade(&queued_input);
        self.native_control.probes.insert(
            key.to_owned(),
            Probe {
                provider,
                binding: binding.into(),
                kind,
                command,
                input: frame.input,
                queued_input,
                previous: frame.revision,
                deadline: Instant::now() + Duration::from_secs(3),
                phase: Phase::Slash,
                model: None,
                value: None,
                closed: None,
                status_before: None,
                read_status: false,
            },
        );
        self.schedule_native_control_poll(key);
        true
    }

    pub(super) fn poll_native_settings_probe(&mut self, key: &str, probe: Probe) {
        let input = probe.queued_input.clone();
        self.advance_native_settings_probe(key, probe);
        if !self.native_control.probes.contains_key(key) && !input.lock().unwrap().is_empty() {
            tracing::warn!(terminal=key, "native settings probe ended before pending keystrokes could be delivered to the original idle composer");
            if self.state.toast.is_none()
                && self.state.toast_config.delivery == crate::config::ToastDelivery::Atum
            {
                self.state.toast = Some(crate::app::state::ToastNotification {
                    kind: crate::app::state::ToastKind::NeedsAttention,
                    title: "终端输入未发送".into(),
                    context: "未能确认原来的输入框，请检查终端后重新输入。".into(),
                    position: None,
                    target: None,
                });
                self.sync_toast_deadline(None);
            }
        }
    }

    fn advance_native_settings_probe(&mut self, key: &str, mut probe: Probe) {
        let Ok(target) = self.resolve_terminal_target(key) else {
            return;
        };
        let Some(runtime) = self.lookup_runtime_sender(target.ws_idx, target.pane_id) else {
            return;
        };
        let now = Instant::now();
        if now > probe.deadline + Duration::from_secs(1)
            || identity(runtime, probe.provider).as_deref() != Some(&probe.binding)
        {
            return;
        }
        if let Some(frame) = runtime.native_frame() {
            if frame.input != probe.input
                || frame.approval(probe.provider, &probe.binding).is_some()
            {
                return;
            }
            let has_input = !probe.queued_input.lock().unwrap().is_empty();
            if probe.phase == Phase::Status
                && probe.value.is_none()
                && frame.revision != probe.previous
            {
                probe.value = runtime
                    .native_status_frame()
                    .filter(|card| card.revision == frame.revision && card.input == frame.input)
                    .zip(probe.status_before.as_ref())
                    .and_then(|(card, before)| card.codex_status_permission(before));
            }
            let status_returned =
                probe.phase == Phase::Status && (probe.value.is_some() || has_input);
            if probe.phase == Phase::Status
                && now >= probe.deadline
                && !has_input
                && probe.value.is_none()
            {
                tracing::debug!(
                    terminal = key,
                    "Codex returned no verifiable permission card before the probe deadline"
                );
                return;
            }
            if (status_returned || probe.phase == Phase::Close && probe.closed.is_some())
                && frame.revision != probe.previous
                && runtime.chat_composer_empty(probe.provider)
                && frame.picker(probe.provider, probe.picker_kind()).is_none()
                && !frame.effort_dialog(probe.provider)
            {
                if probe.read_status && !has_input && now < probe.deadline {
                    // Custom sandbox/approval combinations can leave every preset unmarked.
                    if runtime
                        .native_write(Some(&probe.binding), &frame, b"/status".to_vec())
                        .is_ok()
                    {
                        probe.read_status = false;
                        probe.command = "/status";
                        probe.deadline = now + Duration::from_secs(3);
                        probe.phase = Phase::Slash;
                        probe.closed = None;
                        probe.previous = frame.revision;
                    }
                    self.native_control.probes.insert(key.to_owned(), probe);
                    self.schedule_native_control_poll(key);
                    return;
                }
                if has_input {
                    let native = runtime.agent_inspection();
                    if native.is_none_or(|n| n.busy || n.question.is_some()) {
                        return;
                    }
                    let bytes = bytes::Bytes::copy_from_slice(&probe.queued_input.lock().unwrap());
                    if runtime
                        .replay_native_input(&probe.binding, &frame, bytes)
                        .is_err()
                    {
                        self.native_control.probes.insert(key.to_owned(), probe);
                        self.schedule_native_control_poll(key);
                        return;
                    }
                    probe.queued_input.lock().unwrap().clear();
                }
                let mut state = frame.state(probe.provider, &probe.binding);
                if let Some(model) = probe.model {
                    state.model = Some(model);
                }
                if let Some(value) = probe.value {
                    super::set_current(&mut state, probe.kind, value);
                }
                remember_state(&mut runtime.native_memory(&probe.binding), &mut state);
                return;
            }
            let expired = has_input || now >= probe.deadline;
            if probe.phase != Phase::Status && frame.revision != probe.previous {
                let mut next = probe.clone();
                if let Some(keys) = next.next_keys(&frame, expired) {
                    if next.phase == Phase::Status {
                        let before = runtime.native_status_frame().filter(|card| {
                            card.revision == frame.revision && card.input == frame.input
                        });
                        if before.is_none() {
                            self.native_control.probes.insert(key.to_owned(), probe);
                            self.schedule_native_control_poll(key);
                            return;
                        }
                        next.status_before = before;
                    }
                    match runtime.native_write(Some(&probe.binding), &frame, keys) {
                        Ok(()) => {
                            next.previous = frame.revision;
                            probe = next;
                        }
                        Err("原生界面已变化，请重试") => {}
                        Err(_) => return,
                    }
                }
            }
        }
        self.native_control.probes.insert(key.to_owned(), probe);
        self.schedule_native_control_poll(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(text: &str, cursor_row: usize) -> NativeFrame {
        NativeFrame {
            revision: 2,
            input: 0,
            cursor_row: Some(cursor_row),
            screen_rows: (0..text.lines().count()).collect(),
            indents: text
                .lines()
                .map(|s| (s.len() - s.trim_start().len()) as u16)
                .collect(),
            rows: text.lines().map(|s| s.trim().to_owned()).collect(),
        }
    }

    fn probe(provider: Provider, kind: Kind, command: &'static str) -> Probe {
        Probe {
            provider,
            kind,
            binding: "fixture".into(),
            command,
            input: 0,
            queued_input: Default::default(),
            previous: 0,
            deadline: Instant::now(),
            phase: Phase::Slash,
            model: None,
            value: None,
            closed: None,
            read_status: false,
            status_before: None,
        }
    }

    #[test]
    fn permission_probe_confirms_only_a_live_command_and_reads_the_marked_value() {
        let mut p = probe(Provider::Codex, Kind::Permission, "/permissions");
        let active = "› /permissions  choose what Codex is allowed to do\n› /permissions";
        assert_eq!(p.next_keys(&screen(active, 0), false), None);
        assert_eq!(
            p.next_keys(&screen(&format!("{active}\n› user's draft"), 2), false),
            None
        );
        assert_eq!(p.next_keys(&screen("› /permissions", 0), false), None);
        assert_eq!(p.next_keys(&screen(active, 1), false), Some(vec![b'\r']));
        let menu = screen("Update Model Permissions\n› 1. Full Access\n  2. Ask for approval (current)  Allow workspace writes\n  enter select · esc back",3);
        assert_eq!(p.next_keys(&menu, false), Some(vec![27]));
        assert_eq!(p.value.as_deref(), Some("Ask for approval"));
        assert_eq!(p.next_keys(&menu, false), None);
    }

    #[test]
    fn unmatched_permission_preset_requests_native_status_once() {
        let mut p = probe(Provider::Codex, Kind::Permission, "/permissions");
        p.phase = Phase::Picker;
        let menu = screen("Update Model Permissions\n› 1. Ask for approval\n  2. Full Access\n  enter select · esc back",3);
        assert_eq!(p.next_keys(&menu, false), Some(vec![27]));
        assert!(p.read_status && p.value.is_none());
        assert_eq!(p.next_keys(&menu, false), None);
        let narrow = screen("› /status      show current session\n               configuration and token usage\n  /statusline  configure which items appear\n               in the status line\n› /status",4);
        assert!(completion(&narrow, Provider::Codex, "/status"));
    }

    #[test]
    fn interruption_only_erases_the_probes_exact_draft() {
        let mut p = probe(Provider::Claude, Kind::Effort, "/effort");
        let screen_text = "  ❯ /effort     Set the model's effort level\n    /code-review    Review changes\n─────\n❯ /effort\n─────";
        assert!(completion(
            &screen(screen_text, 3),
            Provider::Claude,
            "/effort"
        ));
        assert_eq!(p.next_keys(&screen("❯ /effort\n❯ my input", 1), true), None);
        assert_eq!(p.next_keys(&screen(screen_text, 3), true), Some(vec![0x15]));
    }

    #[test]
    fn claude_effort_accepts_a_read_only_slider_and_only_sends_escape() {
        let mut p = probe(Provider::Claude, Kind::Effort, "/effort");
        p.phase = Phase::Levels;
        let menu = screen("Effort\n   Faster                 Smarter\n   ──────────▲─────────────      Ultracode  off\n   low     medium     high       tab toggle\n←/→ to adjust · Enter to confirm · Esc to cancel", 4);
        assert_eq!(p.next_keys(&menu, false), Some(vec![27]));
        assert_eq!(p.value.as_deref(), Some("medium"));
    }

    #[test]
    fn codex_advanced_reasoning_enters_only_marked_navigation() {
        let mut p = probe(Provider::Codex, Kind::Effort, "/model");
        p.phase = Phase::Picker;
        let model = screen(
            "Select Model and Effort\n› 1. Example (current)  Model\nenter select · esc back",
            2,
        );
        assert_eq!(p.next_keys(&model, false), Some(vec![b'\r']));
        let levels = screen("Select Reasoning Level for Example\n1. High\n› 2. More reasoning… (current)\nenter select · esc back",3);
        assert_eq!(p.next_keys(&levels, false), Some(vec![b'\r']));
        assert_eq!(p.next_keys(&levels, false), None);
        let advanced = screen("Advanced Reasoning\n1. Max (current)\n› 2. Ultra\nenter default · s session · esc back",3);
        assert_eq!(p.next_keys(&advanced, false), Some(vec![27]));
        assert_eq!(p.value.as_deref(), Some("max"));
        assert_eq!(p.next_keys(&levels, false), Some(vec![27]));
        assert_eq!(p.next_keys(&model, false), Some(vec![27]));
    }

    #[test]
    fn agy_probe_reads_a_scrolled_startup_at_36_columns() {
        let mut probe = probe(Provider::Antigravity, Kind::Effort, "/model");
        let draft = screen("> /model\n────────────────────────────────────\n> /model  Set a model, or run a ...\n  ↑/↓ Navigate · enter Select · tab\nesc to cancel   Gemini 4 Neon · high", 0);
        assert_eq!(probe.next_keys(&draft, false), Some(vec![b'\r']));
        let picker = screen("Switch Model\n  Search:\n          ────────────────────\n> Gemini 4 Neon     (current · 512K)\n  Gemini 3.1 Pro\n  Effort  ◂     ●━━━━━━━━●━━━━━━━━◉─\n               low    medium    high\nKeyboard: ↑/↓ Navigate  ←/→ Effort\n  enter Select  esc Go Back\n                Gemini 4 Neon · high", 9);
        assert_eq!(picker.agy_selected_effort().as_deref(), Some("high"));
        let mut clipped_probe = probe.clone();
        let mut clipped_picker = picker.clone();
        clipped_picker.rows[5] = clipped_picker.rows[5].replace('◉', "●");
        *clipped_picker.rows.last_mut().unwrap() = "Gemini 4 Neon · xhigh".into();
        assert_eq!(
            clipped_probe.next_keys(&clipped_picker, false),
            Some(vec![27])
        );
        assert_eq!(clipped_probe.value.as_deref(), Some("xhigh"));
        assert_eq!(probe.next_keys(&picker, false), Some(vec![27]));
        assert_eq!(probe.model.as_deref(), Some("Gemini 4 Neon"));
        assert_eq!(probe.value.as_deref(), Some("high"));
        let mut gone = picker;
        gone.rows.extend([">".into(), "? for shortcuts".into()]);
        assert!(gone.picker(Provider::Antigravity, Kind::Model).is_none());
    }

    #[test]
    fn agy_reads_effort_only_for_the_current_model() {
        let mut p = probe(Provider::Antigravity, Kind::Effort, "/model");
        p.phase = Phase::Picker;
        let text = "Switch Model\n  Search:\n          ────────────────\n  Gemini A\n> Gemini B    (current · 512K)\n  Effort  ◂            ◉──────────────────────○            ▸\n                      low                   high\nKeyboard: ↑/↓ Navigate  ←/→ Effort  enter Select  esc Go Back";
        assert_eq!(p.next_keys(&screen(text, 7), false), Some(vec![27]));
        assert_eq!(p.value.as_deref(), Some("low"));
        let mut p = probe(Provider::Antigravity, Kind::Effort, "/model");
        p.phase = Phase::Picker;
        let preview = text
            .replace("  Gemini A", "> Gemini A")
            .replace("> Gemini B", "  Gemini B");
        assert_eq!(p.next_keys(&screen(&preview, 7), false), Some(vec![27]));
        assert_eq!(p.value, None);
    }
}
