//! Drive one native dialog per terminal. Every write is tied to the current live frame.
mod effort;
mod startup;
use super::responses::{encode_error, encode_error_body, encode_success};
use crate::api::schema::*;
use crate::app::App;
use crate::codex_transcript::ChatProvider as Provider;
use crate::detect::Agent;
use crate::pane::native_control::{token, NativeFrame, Picker};
use crate::terminal::TerminalRuntime;
use std::collections::HashMap;
use std::time::{Duration, Instant};

type Kind = AgentControlKind;
type Menu = AgentControlMenu;
type State = AgentControlState;
type Reply = std::sync::mpsc::Sender<String>;

#[derive(Default)]
pub(in crate::app) struct Registry {
    pending: HashMap<String, Job>,
    probes: HashMap<String, startup::Probe>,
}

struct Job {
    id: String,
    reply: Reply,
    binding: Option<String>,
    identity: String,
    provider: Provider,
    input: u64,
    deadline: Instant,
    phase: Phase,
    kind: Kind,
    value: Option<String>,
    menu: Option<Menu>,
    seen: Vec<String>,
    previous: Option<u64>,
    verifying: bool,
    at_top: bool,
    effort: Option<effort::Control>,
}

enum Phase {
    Open,
    Slash,
    Picker,
    Close,
    Confirm,
    Verify,
    Approval,
    ApprovalDone,
    Capability(tokio::sync::oneshot::Receiver<String>),
    Cycle,
}

enum Step {
    Wait,
    Done(State),
}

fn identity(runtime: &TerminalRuntime, provider: Provider) -> Option<String> {
    let shell = runtime.child_pid()?;
    let job = crate::detect::foreground_job(shell)?;
    let (kind, _, pid) = crate::detect::identify_agent_process_in_job(&job)?;
    if provider_for(kind)? != provider {
        return None;
    }
    let started = crate::platform::process_start_token(pid)?;
    if runtime.native_binding().is_some() {
        return runtime.native_binding_for(provider, pid, started);
    }
    Some(token((shell, pid, started, provider.label())))
}

fn provider_for(kind: Agent) -> Option<Provider> {
    match kind {
        Agent::Codex => Some(Provider::Codex),
        Agent::Claude => Some(Provider::Claude),
        Agent::Antigravity => Some(Provider::Antigravity),
        _ => None,
    }
}

fn phase_command(kind: Kind) -> &'static str {
    match kind {
        Kind::Model => "/model",
        Kind::Effort => "/effort",
        Kind::Permission => "/permissions",
    }
}

fn prompt_text(row: &str, provider: Provider) -> Option<&str> {
    match provider {
        Provider::Codex => row.strip_prefix(['›', '»']),
        Provider::Claude => row.strip_prefix('❯'),
        Provider::Antigravity => row.strip_prefix('>'),
    }
    .map(str::trim)
}

fn exact_draft(frame: &NativeFrame, provider: Provider, cmd: &str) -> bool {
    frame
        .rows
        .iter()
        .rev()
        .take(16)
        .any(|s| prompt_text(s, provider) == Some(cmd))
}

fn completion(frame: &NativeFrame, provider: Provider, cmd: &str) -> bool {
    exact_draft(frame, provider, cmd)
        && frame
            .rows
            .iter()
            .rev()
            .take(16)
            .filter_map(|s| prompt_text(s, provider))
            .any(|s| {
                s.strip_prefix(cmd)
                    .is_some_and(|t| t.starts_with(char::is_whitespace) && !t.trim().is_empty())
            })
}

fn mode_help(provider: Provider) -> tokio::sync::oneshot::Receiver<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let program = if provider == Provider::Claude {
        "claude"
    } else {
        "agy"
    };
    tokio::spawn(async move {
        let mut cmd =
            tokio::process::Command::from(crate::noninteractive_process::command(program));
        cmd.arg("--help").kill_on_drop(true);
        let result = tokio::time::timeout(Duration::from_secs(3), cmd.output()).await;
        let mut help = String::new();
        if let Ok(Ok(out)) = result {
            if out.status.success() {
                help = String::from_utf8_lossy(&out.stdout).into_owned();
                help.push_str(&String::from_utf8_lossy(&out.stderr));
            }
        }
        let _ = tx.send(help);
    });
    rx
}

fn mode_menu(provider: Provider, current: &str, help: &str) -> Option<Menu> {
    let (flag, allowed): (&str, &[(&str, &str)]) = match provider {
        Provider::Claude => (
            "--permission-mode <mode>",
            &[
                ("manual", "手动确认工具权限"),
                ("auto", "由 Claude 评估每次工具请求"),
                ("acceptEdits", "自动批准文件编辑"),
                ("plan", "只研究并编写计划"),
                ("bypassPermissions", "跳过工具权限检查"),
            ],
        ),
        Provider::Antigravity => (
            "--mode ",
            &[
                ("auto", "由原生策略决定是否请求批准"),
                ("accept-edits", "自动批准文件编辑"),
                ("plan", "只研究并编写计划"),
            ],
        ),
        _ => return None,
    };
    let body = help.split_once(flag)?.1;
    let choices = body.split_once('(')?.1.split_once(')')?.0;
    let options = allowed
        .iter()
        .filter(|(name, _)| {
            choices
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                .any(|word| word == *name)
                && (*name != "bypassPermissions" || current == *name)
        })
        .map(|&(name, desc)| AgentControlOption {
            value: name.into(),
            label: name.into(),
            selected: name == current,
            description: Some(desc.into()),
        })
        .collect::<Vec<_>>();
    options.iter().any(|c| c.selected).then_some(Menu {
        token: String::new(),
        title: "权限模式".into(),
        scope: Some("当前会话".into()),
        description: Some(
            "当前 CLI 声明支持这些模式。可切换的模式受会话策略限制。工具审批仍受进程沙盒限制。"
                .into(),
        ),
        options,
    })
}

fn current(state: &State, kind: Kind) -> Option<&str> {
    match kind {
        Kind::Model => state.model.as_deref(),
        Kind::Effort => state.effort.as_deref(),
        Kind::Permission => state.permission.as_deref(),
    }
}
fn set_current(state: &mut State, kind: Kind, value: String) {
    match kind {
        Kind::Model => state.model = Some(value),
        Kind::Effort => state.effort = Some(value),
        Kind::Permission => state.permission = Some(value),
    }
}
fn remember_state(memory: &mut crate::pane::native_control::Memory, state: &mut State) {
    if state
        .model
        .as_ref()
        .zip(memory.observed.get(&Kind::Model))
        .is_some_and(|(new, previous)| !new.eq_ignore_ascii_case(previous))
    {
        memory.observed.remove(&Kind::Effort);
        memory.effort_read_only_model = None;
    }
    for kind in [Kind::Model, Kind::Permission, Kind::Effort] {
        if let Some(value) = current(state, kind) {
            memory.observed.insert(kind, value.into());
        } else if let Some(value) = memory.observed.get(&kind) {
            set_current(state, kind, value.clone());
        }
    }
    if state.effort_read_only_reason.is_none()
        && state.model.is_some()
        && memory.effort_read_only_model == state.model
    {
        state.effort_read_only_reason = Some(effort::NO_SESSION_KEY.into());
    }
}

fn sign(menu: &mut Menu, identity: &str, kind: Kind) {
    menu.token = token((
        identity,
        kind,
        menu.options
            .iter()
            .map(|c| (&c.value, c.selected))
            .collect::<Vec<_>>(),
    ));
}

impl App {
    pub(crate) fn control_pending(&self, terminal_id: &str) -> bool {
        self.native_control.pending.contains_key(terminal_id)
            || self.native_control.probes.contains_key(terminal_id)
    }
    pub(crate) fn chat_control_state(
        &self,
        runtime: &TerminalRuntime,
        provider: Provider,
        busy: bool,
    ) -> State {
        let empty = NativeFrame {
            screen_rows: Vec::new(),
            revision: 0,
            cursor_row: None,
            input: 0,
            rows: Vec::new(),
            indents: Vec::new(),
        };
        let frame = runtime.native_frame().unwrap_or(empty);
        // The monitor already validated this binding for shell projection. Mutating
        // requests independently check the foreground process at each step.
        let identity = runtime
            .native_binding()
            .unwrap_or_else(|| identity(runtime, provider).unwrap_or_default());
        let mut state = frame.state(provider, &identity);
        if state.effort_read_only_reason.is_none() {
            state.effort_read_only_reason = if state.approval.is_some() {
                Some("请先处理当前原生审批".into())
            } else if busy {
                Some("请等待当前操作结束".into())
            } else if !runtime.chat_composer_empty(provider) {
                Some("请先完成原生输入框中的草稿或关闭原生菜单".into())
            } else {
                None
            };
        }
        if identity.is_empty() {
            state.effort_read_only_reason = Some("尚未确认当前会话".into());
            state.approval = None;
            return state;
        }
        let mut memory = runtime.native_memory(&identity);
        if provider == Provider::Antigravity {
            frame.seed_agy_startup(&mut state, &memory);
        }
        if provider == Provider::Codex {
            let (model, permission, effort) = runtime.codex_recorded_settings();
            for (kind, value) in [
                (Kind::Model, model),
                (Kind::Permission, permission),
                (Kind::Effort, effort),
            ] {
                if let Some(value) = value {
                    if memory.recorded.get(&kind) != Some(&value) {
                        memory.recorded.insert(kind, value.clone());
                        if current(&state, kind).is_none() {
                            set_current(&mut state, kind, value);
                        }
                    }
                }
            }
        }
        remember_state(&mut memory, &mut state);
        state
    }

    pub(crate) fn handle_deferred_control_api_request(
        &mut self,
        req: Request,
        reply: Reply,
    ) -> bool {
        let (target, binding, kind, value, provided, approval, status) = match req.method {
            Method::AgentControlStatus(p) => {
                (p.target, p.binding, Kind::Model, None, None, false, true)
            }
            Method::AgentControlOptions(p) => {
                (p.target, p.binding, p.kind, None, None, false, false)
            }
            Method::AgentControlSet(p) => (
                p.target,
                p.binding,
                p.kind,
                Some(p.value),
                Some(p.token),
                false,
                false,
            ),
            Method::AgentControlApprove(p) => (
                p.target,
                p.binding,
                Kind::Permission,
                Some(p.value),
                Some(p.token),
                true,
                false,
            ),
            _ => return false,
        };
        let fail = |code: &str, msg: &str| {
            let _ = reply.send(encode_error(req.id.clone(), code, msg));
            true
        };
        let target = match self.resolve_terminal_target(&target) {
            Ok(t) => t,
            Err(e) => {
                let _ = reply.send(encode_error_body(req.id, self.agent_target_error_body(e)));
                return true;
            }
        };
        let Some(runtime) = self.lookup_runtime_sender(target.ws_idx, target.pane_id) else {
            return fail("agent_not_ready", "终端尚未就绪");
        };
        if binding
            .as_deref()
            .is_some_and(|b| !runtime.codex_chat_binding_is_current(b))
        {
            return fail("stale_binding", "会话已切换");
        }
        let provider = self
            .state
            .terminals
            .get(target.terminal_id.as_str())
            .and_then(|t| t.effective_known_agent())
            .and_then(provider_for)
            .or_else(|| binding.as_deref().map(Provider::from_binding));
        let Some((provider, identity)) = provider.and_then(|p| Some((p, identity(runtime, p)?)))
        else {
            return fail("agent_not_ready", "当前前台进程不支持原生控制");
        };
        let busy = self
            .state
            .terminals
            .get(target.terminal_id.as_str())
            .is_some_and(|t| {
                matches!(
                    t.state,
                    crate::detect::AgentState::Working | crate::detect::AgentState::Blocked
                )
            });
        if status {
            let busy = busy
                || runtime
                    .agent_inspection()
                    .is_some_and(|i| i.busy || i.question.is_some());
            let control = self.chat_control_state(runtime, provider, busy);
            let _ = reply.send(encode_success(
                req.id,
                ResponseResult::AgentControl { control },
            ));
            return false;
        }
        if self.control_pending(&target.terminal_id) {
            return fail("control_busy", "原生菜单正在处理另一个操作");
        }
        let Some(frame) = runtime.native_frame() else {
            return fail("agent_not_ready", "终端正在刷新");
        };
        if kind == Kind::Effort && provider == Provider::Antigravity {
            return fail("effort_read_only", "此 Agent 在运行中切换会修改默认设置");
        }
        if !approval && frame.approval(provider, &identity).is_some() {
            return fail("agent_blocked", "请先处理当前原生审批");
        }
        let menu = if approval {
            let Some(p) = frame.approval(provider, &identity) else {
                return fail("stale_request", "该审批已结束");
            };
            Some(p.menu)
        } else if provided.is_some() {
            runtime.native_memory(&identity).offered.get(&kind).cloned()
        } else {
            None
        };
        if let Some(ticket) = provided {
            let Some(m) = menu.as_ref().filter(|m| m.token == ticket) else {
                return fail("stale_request", "选项已变化，请刷新");
            };
            if !m.options.iter().any(|c| Some(&c.value) == value.as_ref()) {
                return fail("invalid_option", "选项不在原生列表中");
            }
        }
        if !approval
            && ((kind == Kind::Effort && busy)
                || !runtime.chat_composer_empty(provider)
                || runtime
                    .agent_inspection()
                    .is_some_and(|i| i.busy || i.question.is_some())
                || self
                    .state
                    .terminals
                    .get(target.terminal_id.as_str())
                    .is_some_and(|t| t.state == crate::detect::AgentState::Working))
        {
            return fail(
                "agent_not_ready",
                "请等待当前操作结束，并保留空的原生输入框",
            );
        }
        let phase = if approval {
            Phase::Approval
        } else if kind == Kind::Permission && provider != Provider::Codex {
            Phase::Capability(mode_help(provider))
        } else {
            Phase::Open
        };
        let key = target.terminal_id;
        self.native_control.pending.insert(
            key.clone(),
            Job {
                id: req.id,
                reply,
                binding,
                identity,
                provider,
                input: frame.input,
                deadline: Instant::now() + Duration::from_secs(9),
                phase,
                kind,
                value,
                menu,
                seen: Vec::new(),
                previous: None,
                verifying: false,
                at_top: false,
                effort: (kind == Kind::Effort).then(effort::Control::default),
            },
        );
        self.poll_native_control(&key);
        true
    }

    pub(in crate::app) fn poll_native_control(&mut self, key: &str) {
        if let Some(probe) = self.native_control.probes.remove(key) {
            self.poll_native_settings_probe(key, probe);
            return;
        }
        let Some(mut job) = self.native_control.pending.remove(key) else {
            return;
        };
        let result = (|| {
            let target = self
                .resolve_terminal_target(key)
                .map_err(|_| "终端已关闭")?;
            let runtime = self
                .lookup_runtime_sender(target.ws_idx, target.pane_id)
                .ok_or("终端已关闭")?;
            if identity(runtime, job.provider).as_deref() != Some(&job.identity)
                || job
                    .binding
                    .as_ref()
                    .is_some_and(|b| !runtime.codex_chat_binding_is_current(b))
            {
                return Err("当前会话已切换");
            }
            let now = Instant::now();
            let expired = now > job.deadline;
            if job.effort.is_some() && now > job.deadline + Duration::from_secs(2) {
                return Err("原生界面未确认操作，请查看终端");
            }
            let Some(frame) = runtime.native_frame() else {
                return if expired {
                    Err("终端没有可读取的稳定画面")
                } else {
                    Ok(Step::Wait)
                };
            };
            if frame.input != job.input {
                return Err("终端收到了其他输入，操作已取消");
            }
            if expired && job.effort.is_none() {
                job.dismiss_owned_menu(runtime, &frame);
                return Err("原生界面未确认操作，请查看终端");
            }
            let unchanged = job.previous == Some(frame.revision);
            let mut result = if let Some(mut effort) = job.effort.take() {
                let before_write = effort.clone();
                let advance = if expired || effort.cleanup_since.is_some() {
                    Err("原生界面未确认操作，请查看终端")
                } else if unchanged {
                    Ok((Step::Wait, None))
                } else {
                    effort.advance(
                        &job,
                        runtime,
                        &frame,
                        frame.state(job.provider, &job.identity),
                    )
                };
                let (step, keys) = match advance {
                    Ok(action) => action,
                    Err(error) => {
                        if unchanged
                            && effort
                                .cleanup_since
                                .is_some_and(|time| time.elapsed() < Duration::from_secs(2))
                        {
                            (Step::Wait, None)
                        } else {
                            let keys = effort.cleanup(runtime, &frame, job.provider, error);
                            if matches!(keys, Err(effort::NO_SESSION_KEY)) {
                                let mut memory = runtime.native_memory(&job.identity);
                                memory.effort_read_only_model = frame
                                    .state(job.provider, &job.identity)
                                    .model
                                    .or_else(|| memory.observed.get(&Kind::Model).cloned());
                            }
                            (Step::Wait, keys?)
                        }
                    }
                };
                job.effort = Some(effort);
                if let Some(keys) = keys {
                    match job.write(runtime, &frame, keys) {
                        Err("原生界面已变化，请重试") => {
                            // No bytes reached the PTY. Re-read the screen at the same step.
                            // A changed external input generation cancels on the next poll.
                            job.effort = Some(before_write);
                            Step::Wait
                        }
                        result => result?,
                    }
                } else {
                    step
                }
            } else {
                if unchanged {
                    return Ok(Step::Wait);
                }
                job.advance(runtime, &frame)?
            };
            if let Step::Done(control) = &mut result {
                let mut memory = runtime.native_memory(&job.identity);
                if job.kind == Kind::Effort {
                    memory.effort_read_only_model = None;
                }
                remember_state(&mut memory, control);
                if let Some(m) = &control.menu {
                    memory.offered.insert(job.kind, m.clone());
                }
            }
            Ok(result)
        })();
        match result {
            Ok(Step::Wait) => {
                self.native_control.pending.insert(key.into(), job);
                self.schedule_native_control_poll(key);
            }
            Ok(Step::Done(control)) => {
                let _ = job.reply.send(encode_success(
                    job.id,
                    ResponseResult::AgentControl { control },
                ));
            }
            Err(error) => {
                let _ = job.reply.send(encode_error(
                    job.id,
                    match error {
                        effort::UNSUPPORTED | effort::NO_SESSION_KEY => "effort_read_only",
                        effort::STALE => "stale_request",
                        _ => "native_control_failed",
                    },
                    error,
                ));
            }
        }
    }
    fn schedule_native_control_poll(&self, key: &str) {
        let tx = self.event_tx.clone();
        let key = key.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(45)).await;
            let _ = tx
                .send(crate::events::AppEvent::NativeControlPoll(key))
                .await;
        });
    }
}

impl Job {
    fn write(
        &mut self,
        runtime: &TerminalRuntime,
        frame: &NativeFrame,
        bytes: Vec<u8>,
    ) -> Result<Step, &'static str> {
        runtime.native_write(self.binding.as_deref(), frame, bytes)?;
        self.previous = Some(frame.revision);
        Ok(Step::Wait)
    }

    fn dismiss_owned_menu(&self, runtime: &TerminalRuntime, frame: &NativeFrame) {
        if matches!(self.phase, Phase::Picker | Phase::Confirm | Phase::Close)
            && frame.picker(self.provider, self.kind).is_some()
        {
            let _ = runtime.native_write(self.binding.as_deref(), frame, vec![27]);
        } else if matches!(self.phase, Phase::Slash) {
            let cmd = phase_command(self.kind);
            if exact_draft(frame, self.provider, cmd) {
                let _ = runtime.native_write(self.binding.as_deref(), frame, vec![0x15]);
                // Ctrl+U clears only our exact draft.
            }
        }
    }

    fn advance(
        &mut self,
        runtime: &TerminalRuntime,
        frame: &NativeFrame,
    ) -> Result<Step, &'static str> {
        let mut state = frame.state(self.provider, &self.identity);
        match &mut self.phase {
            Phase::Open => {
                if !runtime.chat_composer_empty(self.provider) {
                    return Ok(Step::Wait);
                }
                self.phase = Phase::Slash;
                self.write(runtime, frame, phase_command(self.kind).as_bytes().to_vec())
            }
            Phase::Slash => {
                let cmd = phase_command(self.kind);
                // Confirm only an exact native completion; unknown slash commands can submit a prompt.
                if !completion(frame, self.provider, cmd) {
                    return Ok(Step::Wait);
                }
                self.phase = Phase::Picker;
                self.write(runtime, frame, vec![b'\r'])
            }
            Phase::Picker => {
                let Some(picker) = frame.picker(self.provider, self.kind) else {
                    return Ok(Step::Wait);
                };
                self.handle_picker(runtime, frame, picker)
            }
            Phase::Close => {
                if !runtime.chat_composer_empty(self.provider) {
                    return Ok(Step::Wait);
                }
                let m = self.menu.clone().ok_or("缺少原生菜单")?;
                if let Some(c) = m.options.iter().find(|c| c.selected) {
                    set_current(&mut state, self.kind, c.value.clone());
                }
                if self.value.is_none() {
                    state.menu = Some(m);
                }
                Ok(Step::Done(state))
            }
            Phase::Confirm => {
                if state.approval.is_some() {
                    return Ok(Step::Done(state));
                }
                if self.provider == Provider::Codex
                    && self.kind == Kind::Model
                    && frame
                        .rows
                        .iter()
                        .any(|s| s.starts_with("Select Reasoning Level for "))
                {
                    let footer = frame.rows.last().ok_or("缺少推理级别选项")?.to_lowercase();
                    if !(footer.contains("esc back") || footer.contains("esc to")) {
                        return Ok(Step::Wait);
                    }
                    self.phase = Phase::Verify;
                    return self.write(
                        runtime,
                        frame,
                        vec![if footer.contains("s session") {
                            b's'
                        } else {
                            b'\r'
                        }],
                    );
                }
                if runtime.chat_composer_empty(self.provider) {
                    self.phase = Phase::Verify;
                }
                Ok(Step::Wait)
            }
            Phase::Verify => {
                if !runtime.chat_composer_empty(self.provider) {
                    return Ok(Step::Wait);
                }
                self.verifying = true;
                self.phase = Phase::Open;
                self.seen.clear();
                Ok(Step::Wait)
            }
            Phase::Approval => {
                let picker = frame
                    .approval(self.provider, &self.identity)
                    .ok_or("原生审批已结束")?;
                let original = self.menu.as_ref().ok_or("缺少审批")?;
                if picker.menu.description != original.description
                    || picker.menu.options != original.options
                    || (self.previous.is_none() && picker.menu.token != original.token)
                {
                    return Err("原生审批已切换");
                }
                let dest = picker
                    .menu
                    .options
                    .iter()
                    .position(|c| Some(&c.value) == self.value.as_ref())
                    .ok_or("审批选项已变化")?;
                if dest != picker.focus {
                    return self.write(runtime, frame, arrow(picker.focus, dest));
                }
                self.phase = Phase::ApprovalDone;
                self.write(runtime, frame, vec![b'\r'])
            }
            Phase::ApprovalDone => {
                // The native CLI can immediately display another approval. Its body identifies it.
                if let Some(now) = state.approval.as_ref() {
                    if self.menu.as_ref().is_some_and(|m| {
                        m.description == now.description && m.options == now.options
                    }) {
                        return Ok(Step::Wait);
                    }
                }
                if self.provider == Provider::Codex
                    && self
                        .menu
                        .as_ref()
                        .is_some_and(|m| m.title == "Enable full access?")
                    && self.value.as_deref() == Some("Yes, continue anyway")
                {
                    self.value = Some("Full Access".into());
                    self.kind = Kind::Permission;
                    self.verifying = true;
                    self.phase = Phase::Open;
                    return Ok(Step::Wait);
                }
                Ok(Step::Done(state))
            }
            Phase::Capability(rx) => {
                let help = match rx.try_recv() {
                    Ok(h) => h,
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return Ok(Step::Wait),
                    Err(_) => return Err("无法读取原生 CLI 能力"),
                };
                let mode = state
                    .permission
                    .as_deref()
                    .ok_or("无法从原生界面确认权限模式")?;
                let mut m = mode_menu(self.provider, mode, &help)
                    .ok_or("当前 CLI 未提供可确认的权限模式")?;
                sign(&mut m, &self.identity, self.kind);
                if self.value.is_none() {
                    state.menu = Some(m);
                    return Ok(Step::Done(state));
                }
                if self.menu.as_ref().map(|old| &old.token) != Some(&m.token) {
                    return Err("权限模式已变化，请刷新");
                }
                self.phase = Phase::Cycle;
                Ok(Step::Wait)
            }
            Phase::Cycle => {
                let Some(mode) = state.permission.clone() else {
                    return Ok(Step::Wait);
                };
                if Some(&mode) == self.value.as_ref() {
                    return Ok(Step::Done(state));
                }
                if !runtime.chat_composer_empty(self.provider) {
                    return Ok(Step::Wait);
                }
                if self.seen.last() == Some(&mode) {
                    return Ok(Step::Wait);
                }
                if self.seen.contains(&mode) {
                    return Err("当前会话的原生循环不提供该模式，已返回原模式");
                }
                self.seen.push(mode);
                self.write(runtime, frame, b"\x1b[Z".to_vec())
            }
        }
    }

    fn handle_picker(
        &mut self,
        runtime: &TerminalRuntime,
        frame: &NativeFrame,
        picker: Picker,
    ) -> Result<Step, &'static str> {
        let focused = &picker.menu.options[picker.focus].value;
        if self.value.is_none() && !self.at_top {
            if picker.more_above {
                return self.write(runtime, frame, b"\x1b[A".to_vec());
            }
            self.at_top = true;
        }
        if let Some(value) = self.value.as_deref() {
            if self.verifying {
                if let Some(current) = picker.menu.options.iter().find(|c| c.selected) {
                    if current.value != value {
                        return Err("原生界面显示的当前值与请求不同");
                    }
                    let mut menu = picker.menu;
                    sign(&mut menu, &self.identity, self.kind);
                    self.menu = Some(menu);
                    self.phase = Phase::Close;
                    return self.write(runtime, frame, vec![27]);
                }
            } else if let Some(index) = picker.menu.options.iter().position(|c| c.value == value) {
                if index != picker.focus {
                    return self.write(runtime, frame, arrow(picker.focus, index));
                }
                if picker.menu.options[index].selected {
                    self.menu = Some(picker.menu);
                    self.phase = Phase::Close;
                    return self.write(runtime, frame, vec![27]);
                }
                let session_only = self.provider == Provider::Claude
                    && frame
                        .rows
                        .last()
                        .is_some_and(|s| s.contains("s to use this session only"));
                self.phase = Phase::Confirm;
                return self.write(
                    runtime,
                    frame,
                    vec![if session_only { b's' } else { b'\r' }],
                );
            }
        } else {
            let m = self.menu.get_or_insert_with(|| {
                let mut m = picker.menu.clone();
                m.options.clear();
                m
            });
            for c in &picker.menu.options {
                if !m.options.iter().any(|other| other.value == c.value) {
                    m.options.push(c.clone())
                }
            }
            if !picker.more_below {
                sign(m, &self.identity, self.kind);
                self.phase = Phase::Close;
                return self.write(runtime, frame, vec![27]);
            }
        }
        if self.seen.last() == Some(focused) {
            return Ok(Step::Wait);
        }
        if self.seen.contains(focused) || self.seen.len() > 150 {
            return Err("原生菜单中找不到该选项");
        }
        self.seen.push(focused.clone());
        let towards_top =
            self.value
                .as_ref()
                .zip(self.menu.as_ref())
                .is_some_and(|(desired, m)| {
                    let index = |s: &str| m.options.iter().position(|c| c.value == s);
                    matches!((index(desired),index(focused)),(Some(dest),Some(now)) if dest<now)
                });
        self.write(
            runtime,
            frame,
            if towards_top { b"\x1b[A" } else { b"\x1b[B" }.to_vec(),
        )
    }
}

fn arrow(from: usize, to: usize) -> Vec<u8> {
    let sequence = if from < to { b"\x1b[B" } else { b"\x1b[A" };
    sequence.repeat(from.abs_diff(to))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_choices_use_the_installed_help_and_current_session() {
        let help="--permission-mode <mode> Permission mode for this session\n (choices: \"auto\", \"manual\", \"bypassPermissions\", \"plan\")";
        let menu = mode_menu(Provider::Claude, "manual", help).unwrap();
        assert_eq!(
            menu.options
                .iter()
                .map(|c| c.value.as_str())
                .collect::<Vec<_>>(),
            vec!["manual", "auto", "plan"]
        );
        assert!(menu.options[0].selected);
        assert!(mode_menu(Provider::Claude, "unknown", help).is_none());
        let menu = mode_menu(
            Provider::Antigravity,
            "plan",
            "--mode Set the agent execution mode for this session (accept-edits, auto, plan)",
        )
        .unwrap();
        assert!(menu.options[2].selected);
    }
}
