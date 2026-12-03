use super::*;

impl Chat {
    pub(super) fn control_action(&mut self, action: ChatControlAction, cx: &mut Context<Self>) {
        let Some(bar) = &self.controls else { return };
        if bar.busy
            || self.target.binding.is_empty()
            || matches!(action, ChatControlAction::Open(kind) if !bar.can_open(kind) || self.question.is_some())
        {
            return;
        }
        if self
            .input
            .send(ClientLoopEvent::DesktopChatControl {
                endpoint_id: self.target.endpoint_id.clone(),
                pane_id: self.target.pane_id.clone(),
                binding: self.target.binding.clone(),
                action,
            })
            .is_err()
        {
            self.error = Some("会话连接已断开。".into());
            cx.notify();
        }
    }

    pub(super) fn control_bar(&self, bar: &ControlBar, cx: &Context<Self>) -> impl IntoElement {
        let mut row = div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap(px(5.))
            .px(px(9.))
            .py(px(4.));
        for (id, kind) in [
            ("model-menu", AgentControlKind::Model),
            ("effort-menu", AgentControlKind::Effort),
            ("permission-menu", AgentControlKind::Permission),
        ] {
            if kind == AgentControlKind::Effort && !bar.effort_supported {
                continue;
            }
            let enabled =
                bar.can_open(kind) && self.question.is_none() && !self.target.binding.is_empty();
            row = row.child(
                div()
                    .id(id)
                    .min_w_0()
                    .truncate()
                    .px(px(6.))
                    .py(px(2.))
                    .rounded_sm()
                    .border_1()
                    .border_color(rgb(0x484848))
                    .text_size(px(12.))
                    .text_color(rgb(if enabled { 0xdadada } else { 0x969696 }))
                    .child(bar.label(kind))
                    .when(enabled, |button| {
                        button
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(0x393939)))
                            .on_click(cx.listener(move |chat, _, window, cx| {
                                chat.focus.focus(window);
                                chat.control_action(ChatControlAction::Open(kind), cx);
                            }))
                    }),
            );
        }
        if bar.busy && !bar.prompt {
            row = row.child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(0xa8a8a8))
                    .child("读取中…"),
            );
        }
        div().flex_none().flex().flex_col().child(row).when_some(
            bar.effort_read_only_reason.as_ref(),
            |panel, reason| {
                panel.child(
                    div()
                        .px(px(9.))
                        .pb(px(4.))
                        .text_size(px(12.))
                        .text_color(rgb(0xb6b6b6))
                        .child(format!("思考程度只读 · {reason}")),
                )
            },
        )
    }
}
