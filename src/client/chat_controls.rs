use crate::api::schema::{AgentControlKind, AgentControlMenu};
use crate::codex_transcript::{ChatOption, ChatQuestion, CodexChat};

pub(super) fn menu_question_id(kind: Option<AgentControlKind>, token: &str) -> String {
    let group = match kind {
        Some(AgentControlKind::Model) => "model",
        Some(AgentControlKind::Effort) => "effort",
        Some(AgentControlKind::Permission) => "permission",
        None => "approval",
    };
    format!("control:{group}:{token}")
}

pub(super) fn initial_option(prompt: &ChatQuestion) -> Option<usize> {
    if prompt.options.is_empty() || prompt.id.starts_with("control:approval:") {
        None
    } else if prompt.id.starts_with("control:") {
        Some(prompt.checked.first().copied().unwrap_or(0))
    } else {
        Some(0)
    }
}

pub(super) fn step_option(cursor: Option<usize>, count: usize, step: isize) -> Option<usize> {
    let last = count.checked_sub(1)?;
    Some(match cursor {
        Some(index) => index.saturating_add_signed(step).min(last),
        None if step > 0 => 0,
        None => last,
    })
}

#[derive(Debug)]
pub(crate) enum ChatControlAction {
    EarlierMessages,
    LiveMessages,
    Open(AgentControlKind),
    Choose { id: String, index: usize },
    Close,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ControlBar {
    pub model: Option<String>,
    pub effort_supported: bool,
    pub effort: Option<String>,
    pub effort_read_only_reason: Option<String>,
    pub permission: Option<String>,
    pub busy: bool,
    pub prompt: bool,
    pub can_close: bool,
    pub error: Option<String>,
}

impl ControlBar {
    pub fn label(&self, kind: AgentControlKind) -> String {
        let (name, value) = match kind {
            AgentControlKind::Model => ("模型", self.model.as_deref()),
            AgentControlKind::Effort => {
                ("思考程度", Some(self.effort.as_deref().unwrap_or("未确认")))
            }
            AgentControlKind::Permission => ("权限", self.permission.as_deref()),
        };
        value.map_or_else(|| name.to_owned(), |value| format!("{name} {value}"))
    }

    pub fn can_open(&self, kind: AgentControlKind) -> bool {
        !self.busy
            && !self.prompt
            && (kind != AgentControlKind::Effort
                || self.effort_supported && self.effort_read_only_reason.is_none())
    }
}

fn effort_read_only_reason(chat: &CodexChat) -> Option<&str> {
    let state = chat.control.as_ref()?;
    if !state.effort_supported {
        return None;
    }
    state
        .effort_read_only_reason
        .as_deref()
        .or_else(|| state.approval.as_ref().map(|_| "请先处理当前审批"))
        .or_else(|| chat.question.as_ref().map(|_| "请先回答当前问题"))
        .or_else(|| chat.thinking.then_some("请等待当前回复完成"))
}

pub(super) fn effort_editable(chat: &CodexChat) -> bool {
    chat.control
        .as_ref()
        .is_some_and(|state| state.effort_supported)
        && effort_read_only_reason(chat).is_none()
}

#[derive(Default)]
pub(crate) struct ChatControls {
    pub menu: Option<(AgentControlKind, AgentControlMenu)>,
    pub pending: bool,
    pub error: Option<String>,
    pub accepted_approval: Option<String>,
}

impl ChatControls {
    pub fn active_menu<'a>(
        &'a self,
        chat: &'a CodexChat,
    ) -> Option<(Option<AgentControlKind>, &'a AgentControlMenu)> {
        let state = chat.control.as_ref()?;
        if let Some(approval) = &state.approval {
            if self.accepted_approval.as_ref() != Some(&approval.token) {
                return Some((None, approval));
            }
        }
        if chat.question.is_some() {
            return None;
        }
        self.menu
            .as_ref()
            .filter(|(kind, _)| *kind != AgentControlKind::Effort || effort_editable(chat))
            .map(|(kind, menu)| (Some(*kind), menu))
    }

    pub fn bar(&self, chat: &CodexChat) -> Option<ControlBar> {
        let state = chat.control.as_ref()?;
        let active = self.active_menu(chat);
        Some(ControlBar {
            model: state.model.clone(),
            effort_supported: state.effort_supported,
            effort: state.effort.clone(),
            effort_read_only_reason: effort_read_only_reason(chat).map(str::to_owned),
            permission: state.permission.clone(),
            busy: self.pending,
            error: self.error.clone(),
            prompt: active.is_some(),
            can_close: active.is_some_and(|(kind, _)| kind.is_some()),
        })
    }

    pub fn question(&self, chat: &CodexChat) -> Option<ChatQuestion> {
        let (kind, menu) = self.active_menu(chat)?;
        let header = match kind {
            Some(AgentControlKind::Model) => "选择模型",
            Some(AgentControlKind::Effort) => "选择思考程度",
            Some(AgentControlKind::Permission) => "选择权限模式",
            None => "等待审批",
        };
        let mut options: Vec<_> = menu
            .options
            .iter()
            .map(|option| ChatOption {
                label: if option.selected && kind.is_some() {
                    format!("{} · 当前", option.label)
                } else {
                    option.label.clone()
                },
                description: option.description.clone().unwrap_or_default(),
                row: None,
            })
            .collect();
        if kind.is_some() {
            options.push(ChatOption {
                label: "取消".into(),
                description: String::new(),
                row: None,
            });
        }
        let mut details = vec![menu.title.clone()];
        if let Some(description) = &menu.description {
            details.extend(
                description
                    .lines()
                    .filter(|line| line.trim() != menu.title.trim())
                    .map(str::to_owned),
            );
        }
        if let Some(scope) = &menu.scope {
            details.push(format!("范围 {scope}"));
        }
        Some(ChatQuestion {
            id: menu_question_id(kind, &menu.token),
            checked: menu
                .options
                .iter()
                .position(|option| option.selected)
                .into_iter()
                .collect(),
            header: header.into(),
            question: details.join("\n"),
            options,
            ..Default::default()
        })
    }
}
