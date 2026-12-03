//! Query the live model and all effort pages before applying a session override.
use super::{
    arrow, completion, exact_draft, token, Kind, Menu, NativeFrame, Provider, State, Step,
    TerminalRuntime,
};
use std::time::Instant;

pub(super) const UNSUPPORTED: &str = "当前原生界面未提供可确认的会话级思考程度选项";
pub(super) const NO_SESSION_KEY: &str = "当前模型的原生菜单未提供仅对本会话生效的思考程度快捷键";
pub(super) const STALE: &str = "模型或思考程度选项已变化，请重新打开菜单";
const USER_CONFIRM: &str = "请在原生终端完成思考程度的额外确认";
const UNCONFIRMED: &str = "原生菜单未确认请求的思考程度";
const MODEL: &str = "/model";
const EFFORT: &str = "/effort";

#[derive(Clone, Copy, PartialEq)]
enum Pass {
    Inspect,
    Apply,
    Verify,
}

#[derive(Clone, Copy)]
enum Phase {
    Open(&'static str),
    Slash(&'static str),
    Model,
    Levels,
    AwaitApply,
    AwaitComposer,
    Close,
}

#[derive(Clone)]
pub(super) struct Control {
    phase: Phase,
    pass: Pass,
    model: Option<String>,
    model_key: Option<String>,
    levels: Option<Menu>,
    next: Option<Pass>,
    failure: Option<&'static str>,
    pub cleanup_since: Option<Instant>,
}

impl Default for Control {
    fn default() -> Self {
        Self {
            phase: Phase::Open(MODEL),
            pass: Pass::Inspect,
            model: None,
            model_key: None,
            levels: None,
            next: None,
            failure: None,
            cleanup_since: None,
        }
    }
}

fn owns_draft(runtime: &TerminalRuntime, provider: Provider, cmd: &str) -> bool {
    matches!(runtime.chat_attachment_editor(provider), Some(crate::pane::AttachmentEditor::Text(text)) if text == cmd)
}

impl Control {
    pub fn cleanup(
        &mut self,
        runtime: &TerminalRuntime,
        frame: &NativeFrame,
        provider: Provider,
        error: &'static str,
    ) -> Result<Option<Vec<u8>>, &'static str> {
        if error == USER_CONFIRM {
            return Err(error);
        }
        let now = self.cleanup_since.get_or_insert_with(Instant::now);
        let error = *self.failure.get_or_insert(error);
        if now.elapsed().as_secs() >= 2 {
            return Err(error);
        }
        if !matches!(self.phase, Phase::Open(MODEL))
            && (frame.effort_dialog(provider) || frame.picker(provider, Kind::Model).is_some())
        {
            self.phase = Phase::Close;
            return Ok(Some(vec![27]));
        }
        if let Phase::Slash(cmd) = self.phase {
            if exact_draft(frame, provider, cmd) && owns_draft(runtime, provider, cmd) {
                self.phase = Phase::Close;
                return Ok(Some(vec![0x15]));
            }
        }
        Err(error)
    }

    pub fn advance(
        &mut self,
        job: &super::Job,
        runtime: &TerminalRuntime,
        frame: &NativeFrame,
        state: State,
    ) -> Result<(Step, Option<Vec<u8>>), &'static str> {
        let provider = job.provider;
        let key = |bytes| Ok((Step::Wait, Some(bytes)));
        let wait = || Ok((Step::Wait, None));
        match self.phase {
            Phase::Open(cmd) => {
                if !runtime.chat_composer_empty(provider) {
                    return wait();
                }
                self.phase = Phase::Slash(cmd);
                key(cmd.as_bytes().to_vec())
            }
            Phase::Slash(cmd) => {
                if !completion(frame, provider, cmd) {
                    return wait();
                }
                self.phase = if cmd == MODEL {
                    Phase::Model
                } else {
                    Phase::Levels
                };
                key(vec![b'\r'])
            }
            Phase::Model => {
                let Some(picker) = frame.picker(provider, Kind::Model) else {
                    return wait();
                };
                let mut selected = picker
                    .menu
                    .options
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.selected);
                let (index, model) = selected.next().ok_or(UNSUPPORTED)?;
                if selected.next().is_some() {
                    return Err(UNSUPPORTED);
                }
                let model_key = token((&model.value, &model.label, &model.description));
                if self
                    .model_key
                    .as_ref()
                    .is_some_and(|previous| previous != &model_key)
                {
                    return Err(STALE);
                }
                self.model_key = Some(model_key);
                self.model = Some(model.label.clone());
                if provider == Provider::Claude {
                    // Read the selected model, then close its picker without applying any setting.
                    self.phase = Phase::Open(EFFORT);
                    return key(vec![27]);
                }
                if picker.menu.title != "Select Model and Effort" {
                    return Err(UNSUPPORTED);
                }
                if index != picker.focus {
                    return key(arrow(picker.focus, index));
                }
                self.phase = Phase::Levels;
                key(vec![b'\r'])
            }
            Phase::Levels => {
                let model = self.model.as_deref().ok_or(UNSUPPORTED)?;
                let Some(page) = frame.effort_page(provider, model) else {
                    if frame.effort_dialog(provider) {
                        return Err(UNSUPPORTED);
                    }
                    return wait();
                };
                if !page.session_only && page.more != Some(page.focus) {
                    return Err(NO_SESSION_KEY);
                }
                let enter_more = |index| {
                    if page.focus == index {
                        vec![b'\r']
                    } else {
                        arrow(page.focus, index)
                    }
                };
                if self.pass == Pass::Apply {
                    let requested = job.value.as_deref().ok_or(STALE)?;
                    let Some(index) = page.menu.options.iter().position(|c| c.value == requested)
                    else {
                        return key(enter_more(page.more.ok_or(STALE)?));
                    };
                    if index != page.focus {
                        if provider == Provider::Claude {
                            return key(if page.focus < index {
                                b"\x1b[C"
                            } else {
                                b"\x1b[D"
                            }
                            .repeat(index.abs_diff(page.focus)));
                        }
                        return key(arrow(page.focus, index));
                    }
                    if !page.session_only {
                        return Err(NO_SESSION_KEY);
                    }
                    self.phase = Phase::AwaitApply;
                    return key(vec![b's']);
                }
                if !page.advanced {
                    self.levels = Some(page.menu.clone());
                }
                if let Some(index) = page.more {
                    return key(enter_more(index));
                }
                let levels = self.levels.as_mut().ok_or(UNSUPPORTED)?;
                if page.advanced {
                    levels.options.extend(page.menu.options);
                }
                let mut selected = levels.options.iter().filter(|c| c.selected);
                let selected_value = &selected.next().ok_or(UNSUPPORTED)?.value;
                if selected.next().is_some() {
                    return Err(UNSUPPORTED);
                }
                levels.token = token((
                    &job.identity,
                    frame.input,
                    &self.model_key,
                    levels
                        .options
                        .iter()
                        .map(|c| (&c.value, c.selected))
                        .collect::<Vec<_>>(),
                ));
                if self.pass == Pass::Verify {
                    if Some(selected_value) != job.value.as_ref() {
                        return Err(UNCONFIRMED);
                    }
                } else if job.value.is_some() {
                    if job.menu.as_ref().map(|m| &m.token) != Some(&levels.token) {
                        return Err(STALE);
                    }
                    if Some(selected_value) != job.value.as_ref() {
                        self.next = Some(Pass::Apply);
                    }
                }
                self.phase = Phase::Close;
                key(vec![27])
            }
            Phase::AwaitApply | Phase::AwaitComposer => {
                if matches!(self.phase, Phase::AwaitApply)
                    && provider == Provider::Claude
                    && frame.effort_dialog(provider)
                    && frame.rows.iter().any(|s| s == "Change effort level?")
                {
                    if frame.claude_cache_confirmation(job.value.as_deref().ok_or(STALE)?) {
                        // The slider already received s. This dialog retains its session scope.
                        self.phase = Phase::AwaitComposer;
                        return key(vec![b'\r']);
                    }
                    return Err(USER_CONFIRM);
                }
                if !runtime.chat_composer_empty(provider) {
                    return wait();
                }
                self.pass = Pass::Verify;
                self.phase = Phase::Open(MODEL);
                self.levels = None;
                wait()
            }
            Phase::Close => {
                if frame.effort_dialog(provider) || frame.picker(provider, Kind::Model).is_some() {
                    return key(vec![27]);
                }
                if !runtime.chat_composer_empty(provider) {
                    return wait();
                }
                if let Some(next) = self.next.take() {
                    self.pass = next;
                    self.phase = Phase::Open(MODEL);
                    self.levels = None;
                    return wait();
                }
                let mut state = state;
                let levels = self.levels.take().ok_or(UNCONFIRMED)?;
                state.effort = levels
                    .options
                    .iter()
                    .find(|c| c.selected)
                    .map(|c| c.value.clone());
                if job.value.is_none() {
                    state.menu = Some(levels);
                }
                Ok((Step::Done(state), None))
            }
        }
    }
}
