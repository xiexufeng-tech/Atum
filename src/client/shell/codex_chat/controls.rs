use super::*;
use crate::api::schema::{
    AgentControlApproveParams, AgentControlOptionsParams, AgentControlSetParams, Method,
    ResponseResult,
};
use crate::client::chat_controls::ControlBar;

pub(super) fn toolbar(
    bar: &ControlBar,
    body: &mut Rect,
    buffer: &mut Buffer,
    style: Style,
    muted: Style,
) -> Vec<(Rect, AgentControlKind)> {
    let labels: Vec<_> = [
        (7, AgentControlKind::Model),
        (9, AgentControlKind::Effort),
        (8, AgentControlKind::Permission),
    ]
    .into_iter()
    .map(|(key, kind)| {
        let label = bar.label(kind);
        if kind == AgentControlKind::Effort && !bar.effort_supported {
            (kind, label)
        } else {
            (kind, format!("F{key} {label}"))
        }
    })
    .collect();
    let mut x = body.x;
    let mut y = body.y;
    let last_row = body.bottom() - 2;
    let mut buttons = Vec::new();
    for (index, (kind, label)) in labels.iter().enumerate() {
        let full_width = Line::raw(label.as_str())
            .width()
            .min(usize::from(body.width)) as u16;
        if x > body.x && full_width > body.right().saturating_sub(x) && y < last_row {
            x = body.x;
            y += 1;
        }
        let remaining = body.right().saturating_sub(x);
        let width = if y == last_row {
            full_width.min(remaining / (labels.len() - index) as u16)
        } else {
            full_width
        };
        if width > 0 {
            let enabled = bar.can_open(*kind);
            buffer.set_stringn(
                x,
                y,
                label,
                usize::from(width),
                if enabled { style } else { muted },
            );
            if enabled {
                buttons.push((Rect::new(x, y, width, 1), *kind));
            }
            x = x.saturating_add(width).saturating_add(1);
        }
    }
    let rows = y - body.y + 1;
    body.y += rows;
    body.height -= rows;
    buttons
}

impl ClientShellState {
    pub(crate) fn desktop_chat_visible(
        &self,
        pane_id: &str,
        binding: &str,
        size: (u16, u16),
    ) -> bool {
        self.can_show_desktop_chats(size.0, size.1)
            && self.snapshot.as_deref().is_some_and(|snapshot| {
                snapshot.panes.iter().any(|pane| {
                    pane.pane_id == pane_id
                        && pane
                            .codex_chat
                            .as_ref()
                            .is_some_and(|chat| chat.binding == binding)
                })
            })
            && self.hits.chats.iter().any(|hit| {
                hit.target.pane_id == pane_id
                    && hit.target.binding == binding
                    && hit
                        .rect
                        .intersection(self.hits.notification_toast)
                        .is_empty()
            })
    }

    pub(crate) fn desktop_chat_control(
        &mut self,
        pane_id: String,
        binding: String,
        action: ChatControlAction,
        outcome: &mut ClientShellInput,
    ) {
        let target = ChatTarget { pane_id, binding };
        match action {
            ChatControlAction::EarlierMessages | ChatControlAction::LiveMessages => {
                if self.active_endpoint_id.is_local() {
                    let draft = self.chat.drafts.entry(target.clone()).or_default();
                    if matches!(action, ChatControlAction::EarlierMessages) {
                        draft.history.earlier(&target.binding);
                    } else {
                        draft.history = Default::default();
                    }
                    outcome.repaint = true;
                }
            }
            action => self.chat_control(&target, action, outcome),
        }
    }

    pub(super) fn chat_control(
        &mut self,
        target: &ChatTarget,
        action: ChatControlAction,
        outcome: &mut ClientShellInput,
    ) {
        let Some(chat) = self
            .snapshot
            .as_deref()
            .and_then(|snap| {
                snap.panes
                    .iter()
                    .find(|pane| pane.pane_id == target.pane_id)
            })
            .and_then(|pane| pane.codex_chat.as_ref())
            .filter(|chat| {
                chat.binding == target.binding && !chat.binding.is_empty() && chat.control.is_some()
            })
        else {
            return;
        };
        let draft = self.chat.drafts.entry(target.clone()).or_default();
        if draft.controls.pending {
            return;
        }
        let active = draft.controls.active_menu(chat);
        let pane_id = target.pane_id.clone();
        let binding = Some(target.binding.clone());
        let (method, open, approval) = match action {
            ChatControlAction::Open(kind)
                if active.is_none()
                    && chat.question.is_none()
                    && (kind != AgentControlKind::Effort
                        || crate::client::chat_controls::effort_editable(chat)) =>
            {
                (
                    Method::AgentControlOptions(AgentControlOptionsParams {
                        target: pane_id,
                        binding,
                        kind,
                    }),
                    Some(kind),
                    None,
                )
            }
            ChatControlAction::Choose { id, index } => {
                let Some((kind, menu)) = active else { return };
                if id != crate::client::chat_controls::menu_question_id(kind, &menu.token) {
                    return;
                }
                if kind.is_some() && index == menu.options.len() {
                    draft.controls.menu = None;
                    outcome.repaint = true;
                    return;
                }
                let Some(option) = menu.options.get(index) else {
                    return;
                };
                let value = option.value.clone();
                let token = menu.token.clone();
                match kind {
                    Some(kind) => (
                        Method::AgentControlSet(AgentControlSetParams {
                            target: pane_id,
                            binding,
                            kind,
                            token,
                            value,
                        }),
                        None,
                        None,
                    ),
                    None => (
                        Method::AgentControlApprove(AgentControlApproveParams {
                            target: pane_id,
                            binding,
                            token: token.clone(),
                            value,
                        }),
                        None,
                        Some(token),
                    ),
                }
            }
            ChatControlAction::Close if active.is_some_and(|(kind, _)| kind.is_some()) => {
                draft.controls.menu = None;
                outcome.repaint = true;
                return;
            }
            _ => return,
        };
        if self.push_endpoint_method_with_kind(
            method,
            PendingEndpointKind::ChatControl {
                target: target.clone(),
                open,
                approval,
            },
            outcome,
        ) {
            let controls = &mut self.chat.drafts.get_mut(target).unwrap().controls;
            controls.pending = true;
            controls.error = None;
            outcome.repaint = true;
        }
    }

    pub(in crate::client::shell) fn complete_chat_control(
        &mut self,
        target: &ChatTarget,
        open: Option<AgentControlKind>,
        approval: Option<String>,
        result: Result<ResponseResult, ClientShellEndpointError>,
    ) -> bool {
        let Some(draft) = self.chat.drafts.get_mut(target) else {
            return false;
        };
        draft.controls.pending = false;
        match result {
            Ok(ResponseResult::AgentControl { control }) => {
                draft.controls.menu = open.zip(control.menu);
                if approval.is_some() {
                    draft.controls.accepted_approval = approval;
                }
                if open.is_some() && draft.controls.menu.is_none() {
                    draft.controls.error = Some("当前会话未返回可选项。".into());
                }
            }
            Err(error) => {
                draft.controls.menu = None;
                draft.controls.error = Some(error.message);
            }
            _ => draft.controls.error = Some("当前会话返回了无法识别的控制结果。".into()),
        }
        true
    }
}
