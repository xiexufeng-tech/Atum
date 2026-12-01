use super::*;
use crate::codex_transcript::{ChatMessage, ChatRole, CodexChat};

fn projected() -> ClientShellSnapshot {
    let mut projection = snapshot();
    projection.panes[0].codex_chat = Some(CodexChat {
        binding: "session-a".into(),
        question: None,
        messages: (0..20)
            .map(|n| ChatMessage {
                role: if n % 2 == 0 {
                    ChatRole::User
                } else {
                    ChatRole::Assistant
                },
                text: format!("Message-{n:02}"),
            })
            .collect(),
    });
    projection
}

fn full_surface(state: &ClientShellState) -> PaneSurfaceFrame {
    let area = state.layout(106, 20).pane_surface;
    let outer = Rect::new(0, 0, area.width, area.height);
    let mut surface = surface();
    surface.frame =
        FrameData::from_ratatui_buffer_with_hyperlinks(&Buffer::empty(outer), None, &[]);
    surface.panes[0].rect = outer.into();
    surface.panes[0].inner_rect = Rect::new(0, 0, outer.width / 2 - 1, outer.height).into();
    surface
}

fn state() -> ClientShellState {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(projected()));
    state.set_pane_surface(full_surface(&state));
    state.compose(106, 20).unwrap();
    state
}

fn key(state: &mut ClientShellState, code: KeyCode) -> ClientShellInput {
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        code,
        KeyModifiers::empty(),
    ))])
}

fn mouse(state: &mut ClientShellState, kind: MouseEventKind, rect: Rect) -> ClientShellInput {
    state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
        kind,
        column: rect.x + 1,
        row: rect.y + 1,
        modifiers: KeyModifiers::empty(),
    })])
}

#[test]
fn codex_chat_routes_paste_send_and_ack_to_the_current_binding() {
    let mut state = state();
    assert_eq!(state.desktop_chat_panels(106, 20).len(), 1);
    assert!(key(&mut state, KeyCode::F(6)).requests.is_empty());
    let text = "中文\nsecond line";
    let paste = state.handle_raw_events(vec![RawInputEvent::Paste(text.into())]);
    assert!(paste.requests.is_empty());
    let sent = key(&mut state, KeyCode::Enter);
    let [ClientMessage::EndpointControl { kind, data }] = &sent.requests[..] else {
        panic!("expected a single chat submission")
    };
    assert_eq!(kind, crate::protocol::CODEX_CHAT_SUBMIT);
    let request: crate::protocol::CodexChatSubmit = serde_json::from_str(data).unwrap();
    assert_eq!(
        (
            request.pane_id.as_str(),
            request.binding.as_str(),
            request.text.as_str()
        ),
        ("pane_1", "session-a", text)
    );
    assert!(key(&mut state, KeyCode::Enter).requests.is_empty());
    assert!(state.codex_chat_submit_result("pane_1", "session-a", text, Some("try again")));
    assert!(!key(&mut state, KeyCode::Enter).requests.is_empty());
    assert!(state.codex_chat_submit_result("pane_1", "session-a", text, None));
    assert!(key(&mut state, KeyCode::Enter).requests.is_empty());
    key(&mut state, KeyCode::Esc);
    let input = key(&mut state, KeyCode::Char('x'));
    assert!(
        matches!(input.requests.as_slice(), [ClientMessage::ClientShellPaneInput { pane_id, .. }] if pane_id=="pane_1")
    );
}

#[test]
fn codex_chat_scroll_and_click_do_not_reach_the_pty() {
    let mut state = state();
    let panel = state.desktop_chat_panels(106, 20).remove(0);
    let history =
        |state: &mut ClientShellState| frame_rows(&state.compose(106, 20).unwrap()).join("\n");
    assert!(history(&mut state).contains("Message-19"));
    for _ in 0..3 {
        let scroll = mouse(&mut state, MouseEventKind::ScrollUp, panel.rect);
        assert!(scroll.requests.is_empty() && scroll.actions.is_empty());
    }
    assert!(!history(&mut state).contains("Message-19"));
    assert!(mouse(
        &mut state,
        MouseEventKind::Down(MouseButton::Left),
        panel.rect
    )
    .requests
    .is_empty());
    assert!(state.chat_input_active());
    let left = state.hits.panes[0].inner_rect;
    mouse(&mut state, MouseEventKind::Down(MouseButton::Left), left);
    assert!(!state.chat_input_active());
}

#[test]
fn codex_chat_geometry_tracks_individual_panes_and_bindings() {
    let mut state = state();
    let mut surface = full_surface(&state);
    let mut split = surface.panes[0].clone();
    split.pane_id = "pane_2".into();
    split.rect = Rect::new(0, 10, 19, 8).into();
    split.inner_rect = split.rect;
    assert!(!crate::ui::codex_chat_geometry_changed(&split, true));
    split.rect.width = 30;
    split.inner_rect.width = 29;
    assert!(crate::ui::codex_chat_geometry_changed(&split, true));
    split.inner_rect.width = 15;
    assert!(!crate::ui::codex_chat_geometry_changed(&split, true));
    assert!(crate::ui::codex_chat_geometry_changed(&split, false));
    surface.panes[0].rect.height = 9;
    surface.panes[0].inner_rect.height = 9;
    surface.panes.push(split);
    let mut projection = projected();
    let mut other = projection.panes[0].clone();
    other.pane_id = "pane_2".into();
    other.codex_chat.as_mut().unwrap().binding = "session-b".into();
    projection.panes.push(other);
    state.set_snapshot(Box::new(projection.clone()));
    state.set_pane_surface(surface);
    state.compose(106, 20).unwrap();
    let panels = state.desktop_chat_panels(106, 20);
    assert_eq!(panels.len(), 2);
    assert!(panels[0].rect.intersection(panels[1].rect).is_empty());
    mouse(
        &mut state,
        MouseEventKind::Down(MouseButton::Left),
        panels[1].rect,
    );
    state.handle_raw_events(vec![RawInputEvent::Paste("private draft".into())]);
    projection.panes[1].codex_chat.as_mut().unwrap().binding = "session-c".into();
    state.set_snapshot(Box::new(projection.clone()));
    state.compose(106, 20).unwrap();
    assert!(!state.chat_input_active());
    projection.panes[1].codex_chat = None;
    state.set_snapshot(Box::new(projection));
    state.compose(106, 20).unwrap();
    assert_eq!(state.desktop_chat_panels(106, 20).len(), 1);
}

fn present_question(state: &mut ClientShellState) {
    use crate::codex_transcript::{ChatOption, ChatQuestion};
    let mut projection = projected();
    projection.panes[0].codex_chat.as_mut().unwrap().question = Some(ChatQuestion {
        id: "call-1/theme".into(),
        header: "Theme".into(),
        question: "Choose a theme".into(),
        options: vec![
            ChatOption {
                label: "Graphite".into(),
                description: "Dark".into(),
                row: Some(1),
            },
            ChatOption {
                label: "Ivory".into(),
                description: "Light".into(),
                row: Some(2),
            },
        ],
    });
    state.set_snapshot(Box::new(projection));
    let mut surface = full_surface(&state);
    let mut buffer = Buffer::empty(Rect::new(0, 0, surface.frame.width, surface.frame.height));
    buffer.set_string(0, 1, "  › 1. Graphite  Dark", Style::default());
    buffer.set_string(0, 2, "    2. Ivory     Light", Style::default());
    surface.frame = FrameData::from_ratatui_buffer_with_hyperlinks(&buffer, None, &[]);
    state.set_pane_surface(surface);
    state.compose(106, 20).unwrap();
}

fn answer_request(outcome: &ClientShellInput) -> crate::protocol::CodexChatAnswer {
    let [ClientMessage::EndpointControl { kind, data }] = outcome.requests.as_slice() else {
        panic!("expected a single structured answer for the original pane")
    };
    assert_eq!(kind, crate::protocol::CODEX_CHAT_SUBMIT);
    let request: crate::protocol::CodexChatSubmit = serde_json::from_str(data).unwrap();
    assert_eq!(request.pane_id, "pane_1");
    assert_eq!(request.binding, "session-a");
    assert!(request.text.is_empty());
    request.answer.unwrap()
}

#[test]
fn codex_question_keyboard_selects_one_answer_and_preserves_the_composer() {
    let mut state = state();
    key(&mut state, KeyCode::F(6));
    state.handle_raw_events(vec![RawInputEvent::Paste("saved draft".into())]);
    present_question(&mut state);
    let frame = frame_rows(&state.compose(106, 20).unwrap()).join("\n");
    assert!(frame.contains("Choose a theme"));
    assert_eq!(frame.matches("Ivory").count(), 2);
    state.handle_raw_events(vec![RawInputEvent::Paste("discard while picking".into())]);
    key(&mut state, KeyCode::Down);
    let answer = answer_request(&key(&mut state, KeyCode::Enter));
    assert_eq!(
        (answer.question_id.as_str(), answer.option),
        ("call-1/theme", 1)
    );
    assert!(key(&mut state, KeyCode::Enter).requests.is_empty());
    assert!(state.codex_chat_answer_result("pane_1", "session-a", &answer, None));
    assert!(key(&mut state, KeyCode::Enter).requests.is_empty());
    state.set_snapshot(Box::new(projected()));
    let frame = frame_rows(&state.compose(106, 20).unwrap()).join("\n");
    assert!(frame.contains("saved draft"));
    assert!(!frame.contains("discard while picking"));
}

#[test]
fn codex_question_click_in_either_panel_returns_the_same_choice() {
    for native in [false, true] {
        let mut state = state();
        present_question(&mut state);
        let panel = state.desktop_chat_panels(106, 20).remove(0);
        let frame = state.compose(106, 20).unwrap();
        let area = if native {
            state.hits.panes[0].inner_rect
        } else {
            panel.rect
        };
        let (x, y) = cell_symbol_position(&frame, area, "2. Ivory");
        let event = |kind| {
            RawInputEvent::Mouse(MouseEvent {
                kind,
                column: x,
                row: y,
                modifiers: KeyModifiers::empty(),
            })
        };
        let answer = answer_request(
            &state.handle_raw_events(vec![event(MouseEventKind::Down(MouseButton::Left))]),
        );
        assert_eq!(answer.option, 1);
        let released = state.handle_raw_events(vec![event(MouseEventKind::Up(MouseButton::Left))]);
        assert!(released.requests.is_empty());
        assert_eq!(state.chat_input_active(), !native);
    }
}

#[test]
fn codex_question_native_click_requires_a_matching_visible_option() {
    for (label, accepted) in [("Ivo…", true), ("Unrelated", false)] {
        let mut state = state();
        present_question(&mut state);
        let mut surface = full_surface(&state);
        let mut buffer = Buffer::empty(Rect::new(0, 0, surface.frame.width, surface.frame.height));
        buffer.set_string(0, 2, format!("    2. {label}   Light"), Style::default());
        surface.frame = FrameData::from_ratatui_buffer_with_hyperlinks(&buffer, None, &[]);
        state.set_pane_surface(surface);
        let frame = state.compose(106, 20).unwrap();
        let (column, row) = cell_symbol_position(&frame, state.hits.panes[0].inner_rect, label);
        let outcome = state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::empty(),
        })]);
        if accepted {
            assert_eq!(answer_request(&outcome).option, 1);
        } else {
            assert!(!outcome.requests.iter().any(|request| matches!(request,
                ClientMessage::EndpointControl { kind, .. } if kind == crate::protocol::CODEX_CHAT_SUBMIT)));
        }
    }
}
