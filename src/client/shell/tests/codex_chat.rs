use super::*;
use crate::codex_transcript::{ChatMessage, ChatRole, CodexChat};

fn projected() -> ClientShellSnapshot {
    let mut projection = snapshot();
    projection.panes[0].codex_chat = Some(CodexChat {
        control: None,
        provider: crate::codex_transcript::ChatProvider::Codex,
        supports_image_input: true,
        supports_file_input: true,
        binding: "session-a".into(),
        thinking: false,
        question: None,
        messages: (0..20)
            .map(|n| ChatMessage {
                role: if n % 2 == 0 {
                    ChatRole::User
                } else {
                    ChatRole::Assistant
                },
                text: format!("Message-{n:02}"),
                images: Vec::new(),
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

#[test]
fn chat_thinking_ticks_without_server_updates_only_while_visible() {
    use crate::client::CHAT_THINKING_INTERVAL;

    let mut state = state();
    let mut projection = projected();
    let dots = |state: &mut ClientShellState| {
        frame_rows(&state.compose(106, 20).unwrap())
            .iter()
            .find_map(|row| {
                row.replace(' ', "")
                    .split_once("正在思考")
                    .map(|(_, tail)| tail.chars().take_while(|&ch| ch == '.').count())
            })
    };

    assert_eq!(dots(&mut state), None);
    assert!(state.chat.next_thinking_frame.is_none());
    projection.panes[0].codex_chat.as_mut().unwrap().thinking = true;
    state.set_snapshot(Box::new(projection.clone()));
    assert_eq!(dots(&mut state), Some(1));
    let first = state.chat.next_thinking_frame.unwrap();
    assert!(!state.tick_chat_thinking(first - std::time::Duration::from_millis(1)));
    assert_eq!(dots(&mut state), Some(1));
    for (index, count) in [2, 3, 1].into_iter().enumerate() {
        let now = first + CHAT_THINKING_INTERVAL * index as u32;
        assert!(state.tick_chat_thinking(now));
        assert_eq!(dots(&mut state), Some(count));
    }

    // A newer snapshot can arrive before its matching surface. The old frame
    // stays on screen, so receiving the pair must not restart the dot cycle.
    let deadline = state.chat.next_thinking_frame.unwrap();
    assert!(state.tick_chat_thinking(deadline));
    projection.revision += 1;
    state.set_snapshot(Box::new(projection.clone()));
    assert!(state.compose(106, 20).is_none());
    let mut surface = full_surface(&state);
    surface.projection_revision = projection.revision;
    state.set_pane_surface(surface);
    assert_eq!(dots(&mut state), Some(2));

    let panel = state.desktop_chat_panels(106, 20).remove(0);
    mouse(&mut state, MouseEventKind::ScrollUp, panel.rect);
    assert_eq!(dots(&mut state), None);
    assert!(!state.tick_chat_thinking(first + CHAT_THINKING_INTERVAL * 3));
    mouse(&mut state, MouseEventKind::ScrollDown, panel.rect);
    assert_eq!(dots(&mut state), Some(1));

    projection.panes[0].codex_chat.as_mut().unwrap().question =
        Some(crate::codex_transcript::ChatQuestion {
            question: "Continue?".into(),
            ..Default::default()
        });
    state.set_snapshot(Box::new(projection.clone()));
    assert_eq!(dots(&mut state), None);
    assert!(state.chat.next_thinking_frame.is_none());

    let chat = projection.panes[0].codex_chat.as_mut().unwrap();
    chat.question = None;
    chat.thinking = false;
    state.set_snapshot(Box::new(projection));
    assert_eq!(dots(&mut state), None);
    assert!(state.chat.next_thinking_frame.is_none());
}

#[test]
fn wrapped_thinking_dots_keep_history_still_and_pause_under_an_overlay() {
    let mut state = state();
    let mut projection = projected();
    projection.panes[0].codex_chat.as_mut().unwrap().thinking = true;
    state.set_snapshot(Box::new(projection));
    let mut surface = full_surface(&state);
    surface.panes[0].rect.width = 24;
    surface.panes[0].inner_rect.width = 11;
    state.set_pane_surface(surface);

    let history = |state: &mut ClientShellState| {
        frame_rows(&state.compose(106, 20).unwrap())
            .join("\n")
            .replace(['.', '\u{a0}'], " ")
    };
    let initial = history(&mut state);
    for _ in 0..3 {
        assert!(state.tick_chat_thinking(state.chat.next_thinking_frame.unwrap()));
        assert_eq!(history(&mut state), initial);
    }

    let mut occlusion = crate::kitty_graphics::surface::Occlusion::default();
    occlusion.cover(state.desktop_chat_panels(106, 20)[0].rect);
    let deadline = state.chat.next_thinking_frame.unwrap();
    state.update_thinking_visibility(106, 20, &occlusion, deadline);
    assert!(!state.tick_chat_thinking(deadline));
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
    assert!(state.codex_chat_submit_result(&request, Some("try again")));
    let retry = submit_request(&mut state);
    assert!(!state.codex_chat_submit_result(&request, None));
    assert!(state.codex_chat_submit_result(&retry, None));
    assert!(key(&mut state, KeyCode::Enter).requests.is_empty());
    key(&mut state, KeyCode::Esc);
    let input = key(&mut state, KeyCode::Char('x'));
    assert!(
        matches!(input.requests.as_slice(), [ClientMessage::ClientShellPaneInput { pane_id, .. }] if pane_id=="pane_1")
    );
}

fn submit_request(state: &mut ClientShellState) -> crate::protocol::CodexChatSubmit {
    let sent = key(state, KeyCode::Enter);
    let [ClientMessage::EndpointControl { data, .. }] = &sent.requests[..] else {
        panic!("expected a chat request")
    };
    serde_json::from_str(data).unwrap()
}

#[test]
fn antigravity_chat_renders_and_submits_to_its_own_binding() {
    let mut state = state();
    let mut snapshot = projected();
    let chat = snapshot.panes[0].codex_chat.as_mut().unwrap();
    chat.provider = crate::codex_transcript::ChatProvider::Antigravity;
    chat.binding = "agy:session-a".into();
    state.set_snapshot(Box::new(snapshot));
    let frame = frame_rows(&state.compose(106, 20).unwrap()).join("\n");
    assert!(frame.contains("Antigravity Chat"));
    let panel = state.desktop_chat_panels(106, 20).remove(0);
    assert_eq!(panel.provider.label(), "Antigravity");
    assert_eq!(panel.binding, "agy:session-a");
    assert_eq!(panel.messages.last().unwrap().text, "Message-19");

    key(&mut state, KeyCode::F(6));
    state.handle_raw_events(vec![RawInputEvent::Paste("你好".into())]);
    let request = submit_request(&mut state);
    assert_eq!(request.binding, "agy:session-a");
    assert_eq!(request.text, "你好");
    assert!(state.codex_chat_submit_result(&request, None));
}

fn red_png() -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(8, 4, image::Rgb([255, 0, 0]))
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    bytes.into_inner()
}

fn has_red_preview(frame: &FrameData) -> bool {
    let red = crate::protocol::color_to_u32(ratatui::style::Color::Rgb(255, 0, 0));
    frame
        .cells
        .iter()
        .any(|cell| cell.symbol == "▀" && cell.fg == red && cell.bg == red)
}

#[test]
fn chat_image_only_draft_survives_failure_and_keeps_new_edits_on_ack() {
    use base64::{engine::general_purpose::STANDARD, Engine};

    let mut state = state();
    key(&mut state, KeyCode::F(6));
    let bytes = red_png();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("my image.png");
    std::fs::write(&path, &bytes).unwrap();
    let paste = || RawInputEvent::Paste(format!("'{}'", path.display()));

    state.handle_raw_events(vec![paste()]);
    assert!(has_red_preview(&state.compose(106, 20).unwrap()));
    let first = submit_request(&mut state);
    assert!(first.text.is_empty());
    assert_eq!(first.images.len(), 1);
    assert_eq!(
        STANDARD.decode(&first.images[0].data_base64).unwrap(),
        bytes
    );
    assert!(key(&mut state, KeyCode::Enter).requests.is_empty());
    assert!(state.codex_chat_submit_result(&first, Some("failed")));
    let retry = submit_request(&mut state);
    assert_eq!(retry.images, first.images);
    state.handle_raw_events(vec![paste(), RawInputEvent::Paste("next".into())]);
    let mut other = retry.clone();
    other.binding = "session-b".into();
    assert!(!state.codex_chat_submit_result(&other, None));
    assert!(!state.codex_chat_submit_result(&first, None));
    assert!(state.codex_chat_submit_result(&retry, None));
    let next = submit_request(&mut state);
    assert_eq!(next.text, "next");
    assert_eq!(next.images.len(), 1);
}

#[test]
fn chat_history_previews_both_roles_and_backspace_removes_the_last_draft_image() {
    let mut state = state();
    let bytes = red_png();
    let preview = crate::codex_transcript::ChatImage::from_bytes(&bytes).unwrap();
    for role in [ChatRole::User, ChatRole::Assistant] {
        let mut snapshot = projected();
        snapshot.panes[0].codex_chat.as_mut().unwrap().messages = vec![ChatMessage {
            role,
            text: String::new(),
            images: vec![preview.clone()],
        }];
        state.set_snapshot(Box::new(snapshot));
        assert!(has_red_preview(&state.compose(106, 20).unwrap()));
    }
    key(&mut state, KeyCode::F(6));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("image.png");
    std::fs::write(&path, &bytes).unwrap();
    assert!(state.drop_chat_image(path.to_str().unwrap()));
    key(&mut state, KeyCode::Backspace);
    assert!(key(&mut state, KeyCode::Enter).requests.is_empty());
    assert!(state.drop_chat_image(path.to_str().unwrap()));
    let mut snapshot = projected();
    snapshot.panes[0].codex_chat.as_mut().unwrap().binding = "new session".into();
    state.set_snapshot(Box::new(snapshot));
    state.compose(106, 20).unwrap();
    key(&mut state, KeyCode::F(6));
    assert!(key(&mut state, KeyCode::Enter).requests.is_empty());
}

#[test]
fn remote_chat_sends_mixed_local_file_contents_without_client_paths_or_pty_events() {
    let mut state = state();
    let profile = SavedSshEndpoint {
        id: crate::client::endpoint::ProfileId::generate(),
        label: "Remote".into(),
        target: "remote.example".into(),
        session: "tests".into(),
        enabled: true,
    };
    let endpoint = ClientEndpointId::Ssh(profile.id.clone());
    state.set_endpoint_catalog(&[profile]);
    state.set_endpoint_status(&endpoint, ClientEndpointStatus::Online);
    let mut snapshot = projected();
    snapshot.boot_id = "remote-boot".into();
    state.set_endpoint_snapshot(&endpoint, Box::new(snapshot));
    assert!(state.activate_endpoint_projection(&endpoint));
    let mut surface = full_surface(&state);
    surface.boot_id = "remote-boot".into();
    state.set_pane_surface(surface);
    state.compose(106, 20).unwrap();

    key(&mut state, KeyCode::F(6));
    assert_eq!(state.clipboard_image_target(), None);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("local-only.png");
    std::fs::write(&path, red_png()).unwrap();
    let bytes = format!("\x1b[200~'{}'\x1b[201~", path.display());
    let paste = state.handle_input_bytes(bytes.as_bytes());
    assert!(paste.repaint && paste.requests.is_empty());
    let notes = dir.path().join("本地 notes.txt");
    std::fs::write(&notes, b"local-only contents").unwrap();
    let bytes = format!("\x1b[200~'{}'\x1b[201~", notes.display());
    let paste = state.handle_input_bytes(bytes.as_bytes());
    assert!(paste.repaint && paste.requests.is_empty());
    let sent = submit_request(&mut state);
    assert!(sent.text.is_empty());
    assert_eq!(sent.images.len(), 2);
    assert_eq!(sent.images[1].name, "本地 notes.txt");
    use base64::{engine::general_purpose::STANDARD, Engine};
    assert_eq!(
        STANDARD.decode(&sent.images[1].data_base64).unwrap(),
        b"local-only contents"
    );
    assert!(!serde_json::to_string(&sent)
        .unwrap()
        .contains(dir.path().to_str().unwrap()));
}

#[test]
fn old_server_blocks_attachment_submission_but_keeps_the_draft() {
    let mut state = state();
    let mut snapshot = projected();
    snapshot.panes[0]
        .codex_chat
        .as_mut()
        .unwrap()
        .supports_image_input = false;
    state.set_snapshot(Box::new(snapshot.clone()));
    state.compose(106, 20).unwrap();
    key(&mut state, KeyCode::F(6));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("image.png");
    std::fs::write(&path, red_png()).unwrap();
    assert!(state.drop_chat_image(path.to_str().unwrap()));
    assert!(key(&mut state, KeyCode::Enter).requests.is_empty());
    assert_eq!(
        state.endpoint_error.as_deref(),
        Some(crate::client::CHAT_IMAGES_UNSUPPORTED)
    );

    snapshot.panes[0]
        .codex_chat
        .as_mut()
        .unwrap()
        .supports_image_input = true;
    state.set_snapshot(Box::new(snapshot));
    state.compose(106, 20).unwrap();
    assert_eq!(submit_request(&mut state).images.len(), 1);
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
        ..Default::default()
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

#[test]
fn claude_custom_answer_preserves_the_message_draft_and_checks_acknowledgements() {
    let mut state = state();
    key(&mut state, KeyCode::F(6));
    state.handle_raw_events(vec![RawInputEvent::Paste("message draft".into())]);
    present_question(&mut state);
    let mut snapshot = state.snapshot.as_deref().unwrap().clone();
    let chat = snapshot.panes[0].codex_chat.as_mut().unwrap();
    chat.provider = crate::codex_transcript::ChatProvider::Claude;
    chat.question.as_mut().unwrap().custom_option = Some(1);
    state.set_snapshot(Box::new(snapshot));
    let frame = frame_rows(&state.compose(106, 20).unwrap()).join("\n");
    assert!(frame.contains("Claude Code Chat"));
    assert_eq!(
        state.desktop_chat_panels(106, 20)[0].provider.label(),
        "Claude Code"
    );
    key(&mut state, KeyCode::Down);
    assert!(key(&mut state, KeyCode::Enter).requests.is_empty());
    assert!(key(&mut state, KeyCode::Enter).requests.is_empty());
    state.handle_raw_events(vec![RawInputEvent::Paste("自定义回答".into())]);
    let answer = answer_request(&key(&mut state, KeyCode::Enter));
    assert_eq!(answer.option, 1);
    assert_eq!(answer.custom_text.as_deref(), Some("自定义回答"));
    let mut other = answer.clone();
    other.custom_text = Some("前一次回答".into());
    assert!(!state.codex_chat_answer_result("pane_1", "session-a", &other, None));
    assert!(state.codex_chat_answer_result("pane_1", "session-a", &answer, None));
    state.set_snapshot(Box::new(projected()));
    let frame = frame_rows(&state.compose(106, 20).unwrap()).join("\n");
    assert!(frame.contains("message draft"));
}

#[test]
fn claude_multi_select_shows_native_checks_and_unlocks_the_next_action() {
    let mut state = state();
    present_question(&mut state);
    let mut snapshot = state.snapshot.as_deref().unwrap().clone();
    let chat = snapshot.panes[0].codex_chat.as_mut().unwrap();
    chat.provider = crate::codex_transcript::ChatProvider::Claude;
    let prompt = chat.question.as_mut().unwrap();
    prompt.multi_select = true;
    prompt.advance_option = Some(1);
    prompt.options[1].label = "Next".into();
    state.set_snapshot(Box::new(snapshot.clone()));
    let frame = frame_rows(&state.compose(106, 20).unwrap()).join("\n");
    assert!(frame.contains("☐ Graphite"));
    key(&mut state, KeyCode::F(6));
    let toggle = answer_request(&key(&mut state, KeyCode::Char(' ')));
    assert_eq!(toggle.option, 0);
    assert!(key(&mut state, KeyCode::Char(' ')).requests.is_empty());
    let question = snapshot.panes[0]
        .codex_chat
        .as_mut()
        .unwrap()
        .question
        .as_mut()
        .unwrap();
    question.checked = vec![0];
    question.id = "call-1/theme/checked-0".into();
    state.set_snapshot(Box::new(snapshot));
    let frame = frame_rows(&state.compose(106, 20).unwrap()).join("\n");
    assert!(frame.contains("☑ Graphite"));
    assert!(frame.contains("2. Next"));
    assert!(!state.codex_chat_answer_result("pane_1", "session-a", &toggle, None));
    key(&mut state, KeyCode::Down);
    let next = answer_request(&key(&mut state, KeyCode::Enter));
    assert_eq!(next.option, 1);
    assert_eq!(next.question_id, "call-1/theme/checked-0");
}

#[test]
fn claude_native_rows_route_clicks_to_the_current_question() {
    for (index, row) in [
        (0, "❯ 1. [✔] Mobile"),
        (1, "  2. [ ] Type something"),
        (2, "     Submit"),
    ] {
        let mut state = state();
        present_question(&mut state);
        let mut projection = state.snapshot.as_deref().unwrap().clone();
        let chat = projection.panes[0].codex_chat.as_mut().unwrap();
        chat.provider = crate::codex_transcript::ChatProvider::Claude;
        let question = chat.question.as_mut().unwrap();
        question.multi_select = true;
        question.checked = vec![0];
        question.custom_option = Some(1);
        question.advance_option = Some(2);
        question.options = ["Mobile", "Type something", "Submit"]
            .into_iter()
            .enumerate()
            .map(|(i, label)| crate::codex_transcript::ChatOption {
                label: label.into(),
                description: String::new(),
                row: Some(i as u16 + 1),
            })
            .collect();
        state.set_snapshot(Box::new(projection));
        let mut surface = full_surface(&state);
        let mut buffer = Buffer::empty(Rect::new(0, 0, surface.frame.width, surface.frame.height));
        buffer.set_string(0, index as u16 + 1, row, Style::default());
        surface.frame = FrameData::from_ratatui_buffer_with_hyperlinks(&buffer, None, &[]);
        state.set_pane_surface(surface);
        state.compose(106, 20).unwrap();
        let native = state.hits.panes[0].inner_rect;
        let click = state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: native.x + 3,
            row: native.y + index as u16 + 1,
            modifiers: KeyModifiers::empty(),
        })]);
        if index == 1 {
            assert!(click.requests.is_empty());
            assert!(state.chat_input_active());
            state.handle_raw_events(vec![RawInputEvent::Paste("Browser".into())]);
            assert_eq!(
                answer_request(&key(&mut state, KeyCode::Enter))
                    .custom_text
                    .as_deref(),
                Some("Browser")
            );
        } else {
            assert_eq!(answer_request(&click).option, index);
        }
    }
}

fn control_state() -> crate::api::schema::AgentControlState {
    crate::api::schema::AgentControlState {
        provider: "codex".into(),
        model: Some("model-a".into()),
        permission: Some("ask".into()),
        effort_supported: true,
        effort: Some("high".into()),
        effort_read_only_reason: None,
        menu: None,
        approval: None,
    }
}

fn control_menu(token: &str) -> crate::api::schema::AgentControlMenu {
    use crate::api::schema::{AgentControlMenu, AgentControlOption};
    AgentControlMenu {
        token: token.into(),
        title: "选择".into(),
        description: Some("操作详情".into()),
        scope: Some("当前工作区".into()),
        options: ["a", "b"]
            .iter()
            .enumerate()
            .map(|(index, &value)| AgentControlOption {
                value: value.into(),
                label: value.into(),
                description: None,
                selected: index == 0,
            })
            .collect(),
    }
}

#[test]
fn chat_controls_set_model_effort_and_permission_without_submitting_the_draft() {
    use crate::api::schema::{AgentControlKind, Method, ResponseResult};
    let mut state = state();
    let mut projection = projected();
    projection.panes[0].codex_chat.as_mut().unwrap().control = Some(control_state());
    state.set_snapshot(Box::new(projection.clone()));
    state.compose(106, 20).unwrap();
    key(&mut state, KeyCode::F(6));
    state.handle_raw_events(vec![RawInputEvent::Paste("草稿".into())]);
    for (function, kind) in [
        (7, AgentControlKind::Model),
        (9, AgentControlKind::Effort),
        (8, AgentControlKind::Permission),
    ] {
        let open = key(&mut state, KeyCode::F(function));
        let [ClientShellAction::Endpoint { request, .. }] = open.actions.as_slice() else {
            panic!("expected options request")
        };
        assert!(matches!(&request.method, Method::AgentControlOptions(p)
            if p.kind == kind && p.binding.as_deref() == Some("session-a") && p.target == "pane_1"));
        assert!(key(&mut state, KeyCode::Enter).requests.is_empty());
        let result = ResponseResult::AgentControl {
            control: crate::api::schema::AgentControlState {
                menu: Some(control_menu("options-1")),
                ..control_state()
            },
        };
        assert!(
            state
                .handle_endpoint_result(&projection.boot_id, &request.id, Ok(result))
                .0
        );
        state.compose(106, 20).unwrap();
        let panel = state.desktop_chat_panels(106, 20).remove(0);
        let prompt = panel.question.unwrap();
        if kind == AgentControlKind::Effort {
            assert_eq!(prompt.header, "选择思考程度");
            assert_eq!(prompt.id, "control:effort:options-1");
            assert_eq!(panel.controls.unwrap().effort.as_deref(), Some("high"));
        }
        assert!(prompt.options[0].label.ends_with("当前"));
        assert_eq!(prompt.options.last().unwrap().label, "取消");
        key(&mut state, KeyCode::Down);
        let apply = key(&mut state, KeyCode::Enter);
        assert!(apply.requests.is_empty());
        let [ClientShellAction::Endpoint { request, .. }] = apply.actions.as_slice() else {
            panic!("expected set request")
        };
        assert!(matches!(&request.method, Method::AgentControlSet(p)
            if p.kind == kind && p.token == "options-1" && p.value == "b" && p.binding.as_deref() == Some("session-a")));
        assert!(key(&mut state, KeyCode::Enter).actions.is_empty());
        state.handle_endpoint_result(
            &projection.boot_id,
            &request.id,
            Ok(ResponseResult::AgentControl {
                control: control_state(),
            }),
        );
        state.compose(106, 20).unwrap();
    }
    assert_eq!(submit_request(&mut state).text, "草稿");
}

#[test]
fn empty_conversation_updates_setting_labels_without_user_input() {
    let mut shell = state();
    let mut snapshot = projected();
    let chat = snapshot.panes[0].codex_chat.as_mut().unwrap();
    chat.messages.clear();
    chat.control = Some(crate::api::schema::AgentControlState {
        model: None,
        permission: None,
        effort: None,
        ..control_state()
    });
    for ready in [false, true] {
        if ready {
            snapshot.panes[0].codex_chat.as_mut().unwrap().control = Some(control_state());
        }
        shell.set_snapshot(Box::new(snapshot.clone()));
        let screen = frame_rows(&shell.compose(106, 20).unwrap())
            .join("")
            .replace(' ', "");
        let panel = shell.desktop_chat_panels(106, 20).remove(0);
        assert!(panel.messages.is_empty());
        let bar = panel.controls.unwrap();
        use crate::api::schema::AgentControlKind::{Effort, Model, Permission};
        for kind in [Model, Effort, Permission] {
            let label = bar.label(kind);
            assert_eq!(label.contains("未确认"), !ready);
            assert!(screen.contains(&label.replace(' ', "")), "{label}");
        }
    }
}

#[test]
fn chat_effort_shows_session_value_and_disables_all_entry_points_when_read_only() {
    use crate::api::schema::AgentControlKind;
    use crate::client::chat_controls::ChatControlAction;

    let mut state = state();
    key(&mut state, KeyCode::F(6));
    for (supported, thinking, approval, reason, expected) in [
        (
            true,
            false,
            false,
            Some("原生输入框有内容"),
            Some("原生输入框有内容"),
        ),
        (true, true, false, None, Some("请等待当前回复完成")),
        (true, false, true, None, Some("请先处理当前审批")),
        (false, false, false, None, Some("请更新并重启后台")),
    ] {
        let mut projection = projected();
        let chat = projection.panes[0].codex_chat.as_mut().unwrap();
        chat.thinking = thinking;
        chat.control = Some(crate::api::schema::AgentControlState {
            effort_supported: supported,
            effort_read_only_reason: reason.map(str::to_owned),
            approval: approval.then(|| control_menu("approval")),
            model: Some("model-a fast".into()),
            ..control_state()
        });
        state.set_snapshot(Box::new(projection));
        let rows = frame_rows(&state.compose(106, 20).unwrap());
        let screen = rows.join("").replace(' ', "");
        assert!(screen.contains("F7模型model-afast"));
        assert!(screen.contains("F8权限ask"));
        assert!(screen.contains("思考程度high"));
        assert_eq!(screen.contains("F9思考程度high"), supported);
        let panel = state.desktop_chat_panels(106, 20).remove(0);
        let bar = panel.controls.unwrap();
        assert_eq!(bar.effort_read_only_reason.as_deref(), expected);
        if let Some(reason) = expected {
            assert!(screen.contains(reason));
        }
        assert!(!bar.can_open(AgentControlKind::Effort));
        assert!(key(&mut state, KeyCode::F(9)).actions.is_empty());
        let mut click = ClientShellInput::default();
        state.desktop_chat_control(
            panel.pane_id,
            panel.binding,
            ChatControlAction::Open(AgentControlKind::Effort),
            &mut click,
        );
        assert!(click.actions.is_empty());
    }
}

#[test]
fn chat_shows_read_only_effort_with_an_older_daemon() {
    use crate::api::schema::AgentControlKind;
    let mut shell = state();
    let mut snapshot = projected();
    let chat = snapshot.panes[0].codex_chat.as_mut().unwrap();
    chat.control = Some(
        serde_json::from_value(serde_json::json!({
            "provider": "codex", "model": "model-a", "permission": "ask"
        }))
        .unwrap(),
    );
    shell.set_snapshot(Box::new(snapshot));
    let screen = frame_rows(&shell.compose(106, 20).unwrap())
        .join("")
        .replace(' ', "");
    assert!(screen.contains("思考程度未确认"));
    assert!(!screen.contains("F9"));
    let bar = shell
        .desktop_chat_panels(106, 20)
        .remove(0)
        .controls
        .unwrap();
    assert_eq!(bar.label(AgentControlKind::Effort), "思考程度 未确认");
    assert!(!bar.can_open(AgentControlKind::Effort));
    assert!(bar
        .effort_read_only_reason
        .unwrap()
        .contains("请更新并重启后台"));
}

#[test]
fn chat_approval_uses_the_current_native_token_and_scope_in_both_views() {
    use crate::api::schema::Method;
    use crate::client::chat_controls::ChatControlAction;
    let mut state = state();
    let mut projection = projected();
    let chat = projection.panes[0].codex_chat.as_mut().unwrap();
    chat.control = Some(crate::api::schema::AgentControlState {
        approval: Some(control_menu("approval-1")),
        ..control_state()
    });
    state.set_snapshot(Box::new(projection.clone()));
    state.compose(106, 20).unwrap();
    let p = state.desktop_chat_panels(106, 20).remove(0);
    let q = p.question.unwrap();
    assert_eq!(q.header, "等待审批");
    assert!(q.question.contains("当前工作区"));
    assert_eq!(q.options.len(), 2);
    let mut outcome = ClientShellInput::default();
    key(&mut state, KeyCode::F(6));
    assert!(key(&mut state, KeyCode::Enter).actions.is_empty());
    let first_id = q.id;
    projection.panes[0]
        .codex_chat
        .as_mut()
        .unwrap()
        .control
        .as_mut()
        .unwrap()
        .approval = Some(control_menu("approval-2"));
    state.set_snapshot(Box::new(projection));
    state.compose(106, 20).unwrap();
    state.desktop_chat_control(
        p.pane_id.clone(),
        p.binding.clone(),
        ChatControlAction::Choose {
            id: first_id,
            index: 0,
        },
        &mut outcome,
    );
    assert!(outcome.actions.is_empty());
    let second = state
        .desktop_chat_panels(106, 20)
        .remove(0)
        .question
        .unwrap();
    state.desktop_chat_control(
        p.pane_id,
        p.binding,
        ChatControlAction::Choose {
            id: second.id,
            index: 1,
        },
        &mut outcome,
    );
    let [ClientShellAction::Endpoint { request, .. }] = outcome.actions.as_slice() else {
        panic!("expected approval request")
    };
    assert!(matches!(&request.method, Method::AgentControlApprove(p)
        if p.token == "approval-2" && p.value == "b" && p.binding.as_deref() == Some("session-a")));
}

#[test]
fn plus_opens_path_input_and_mixed_drafts_remove_the_selected_attachment() {
    let dir = tempfile::tempdir().unwrap();
    let text = dir.path().join("notes.txt");
    let png = dir.path().join("image.png");
    std::fs::write(&text, b"notes").unwrap();
    std::fs::write(&png, red_png()).unwrap();

    let mut state = state();
    key(&mut state, KeyCode::F(6));
    key(&mut state, KeyCode::Char('+'));
    let frame = frame_rows(&state.compose(106, 20).unwrap()).join("\n");
    assert!(frame.replace(' ', "").contains("文件路径"));
    state.handle_raw_events(vec![RawInputEvent::Paste(
        text.to_string_lossy().into_owned(),
    )]);
    assert!(key(&mut state, KeyCode::Enter).requests.is_empty());
    let frame = frame_rows(&state.compose(106, 20).unwrap()).join("\n");
    assert!(frame.contains("notes.txt"));
    assert!(frame.contains("5 B"));
    state.handle_raw_events(vec![RawInputEvent::Paste(
        png.to_string_lossy().into_owned(),
    )]);
    let mixed = submit_request(&mut state);
    assert_eq!(mixed.images.len(), 2);
    assert!(
        matches!(mixed.to_message(), ClientMessage::EndpointControl {kind, ..} if kind == crate::protocol::CHAT_ATTACHMENT_SUBMIT)
    );
    assert_eq!(mixed.images[0].name, "notes.txt");
    assert_eq!(
        mixed.images[1].kind,
        crate::protocol::ChatAttachmentKind::Image
    );
    assert!(state.codex_chat_submit_result(&mixed, Some("retry")));
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        KeyCode::Char('1'),
        KeyModifiers::ALT,
    ))]);
    let retry = submit_request(&mut state);
    assert_eq!(retry.images, mixed.images[1..]);
    assert!(
        matches!(retry.to_message(), ClientMessage::EndpointControl {kind, ..} if kind == crate::protocol::CHAT_IMAGE_SUBMIT)
    );
}
