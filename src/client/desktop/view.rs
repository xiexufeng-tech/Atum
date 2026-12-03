use super::*;
use crate::platform::PrefixInputSource as _;
use crate::raw_input::RawInputEvent;
use gpui::{
    canvas, div, prelude::*, rgb, ClipboardItem, Context, ElementInputHandler, FocusHandle,
    MouseButton, Render, Window,
};

pub(super) struct Desktop {
    pub(super) focus: FocusHandle,
    pub(super) frame: Option<Arc<FrameData>>,
    pub(super) marked: String,
    pub(super) insertion: std::ops::Range<usize>,
    images: images::Scene,
    pub(super) panels: chat::Panels,
    pub(super) terminal_buttons: std::collections::HashSet<MouseButton>,
    pub(super) input: mpsc::UnboundedSender<ClientLoopEvent>,
    dimensions: Geometry,
    source: crate::platform::RealPrefixInputSource,
    pub(super) command_keys: Arc<std::sync::atomic::AtomicBool>,
    fixed_light: Option<bool>,
    light: bool,
    error: Option<String>,
    pub(super) scroll_remainder: f32,
}

impl Desktop {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window);
        let dimensions = geometry(window.viewport_size());
        let (input, input_rx) = mpsc::unbounded_channel();
        let (effects, mut output) = mpsc::unbounded_channel();
        let latest = Arc::new(Mutex::new(None));
        let command_keys = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let host = Arc::new(Host {
            command_keys: command_keys.clone(),
            initial_geometry: dimensions,
            input: Mutex::new(Some(input_rx)),
            latest: latest.clone(),
            effects: effects.clone(),
        });
        std::thread::Builder::new()
            .name("atum-session-client".into())
            .spawn(move || {
                HOST.with(|slot| {
                    let _ = slot.set(host);
                });
                let result = super::super::run_client_with_mode(
                    None,
                    None,
                    "connecting native window to session",
                );
                let _ = effects.send(Effect::End(result));
            })
            .expect("create session client thread");
        cx.spawn_in(window, async move |this, cx| {
            while let Some(effect) = output.recv().await {
                if this
                    .update_in(cx, |view, window, cx| match effect {
                        Effect::Paint => {
                            if let Some(frame) = latest.lock().unwrap().take() {
                                view.images.update(&frame.graphics.images, window);
                                view.panels.present(
                                    frame.chat_panels,
                                    &view.input,
                                    &view.focus,
                                    window,
                                    cx,
                                );
                                view.frame = Some(Arc::new(frame.frame));
                            }
                            cx.notify();
                        }
                        Effect::ChooseChatOption {
                            target,
                            question_id,
                            option,
                        } => {
                            view.panels
                                .choose_option(&target, &question_id, option, window, cx);
                        }
                        Effect::ChatSubmitResult {
                            endpoint_id,
                            result,
                        } => {
                            view.panels.submit_result(endpoint_id, result, cx);
                        }
                        Effect::AsciiInput(active) => {
                            if active {
                                view.source.switch_to_ascii();
                            } else {
                                view.source.restore();
                            }
                        }
                        Effect::Theme(light) => {
                            view.fixed_light = light;
                            view.sync_appearance(window, cx);
                        }
                        Effect::Title(title) => window.set_window_title(if title.is_empty() {
                            APP_NAME
                        } else {
                            &title
                        }),
                        Effect::Clipboard(text) => {
                            cx.write_to_clipboard(ClipboardItem::new_string(text))
                        }
                        Effect::End(Ok(())) => window.remove_window(),
                        Effect::End(Err(err)) => {
                            view.error = Some(err.to_string());
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.observe_window_activation(window, |view, window, _| {
            view.send(if window.is_window_active() {
                RawInputEvent::OuterFocusGained
            } else {
                RawInputEvent::OuterFocusLost
            });
        })
        .detach();
        cx.observe_window_appearance(window, |view, window, cx| {
            view.sync_appearance(window, cx);
        })
        .detach();

        Self {
            focus,
            images: images::Scene::default(),
            panels: chat::Panels::default(),
            terminal_buttons: Default::default(),
            frame: None,
            dimensions,
            source: Default::default(),
            command_keys,
            fixed_light: Some(false),
            light: false,
            marked: String::new(),
            insertion: 0..0,
            input,
            error: None,
            scroll_remainder: 0.,
        }
    }
    pub(super) fn send(&self, event: RawInputEvent) {
        let _ = self.input.send(ClientLoopEvent::DesktopInput(event));
    }
}

impl Desktop {
    fn sync_appearance(&mut self, window: &Window, cx: &mut Context<Self>) {
        use crate::terminal_theme::{DefaultColorKind, HostAppearance, RgbColor};
        use gpui::WindowAppearance;
        self.light = self.fixed_light.unwrap_or(matches!(
            window.appearance(),
            WindowAppearance::Light | WindowAppearance::VibrantLight
        ));
        self.send(RawInputEvent::HostColorSchemeChanged(if self.light {
            HostAppearance::Light
        } else {
            HostAppearance::Dark
        }));
        for (kind, color) in [
            (DefaultColorKind::Background, paint::background(self.light)),
            (DefaultColorKind::Foreground, paint::foreground(self.light)),
        ] {
            self.send(RawInputEvent::HostDefaultColor {
                kind,
                color: RgbColor {
                    r: (color >> 16) as u8,
                    g: (color >> 8) as u8,
                    b: color as u8,
                },
            });
        }
        cx.notify();
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.source.restore();
    }
}

impl Render for Desktop {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dims = geometry(window.viewport_size());
        if self.dimensions != dims {
            self.dimensions = dims;
            let (cols, rows, w, h, exact) = dims;
            let _ = self
                .input
                .send(ClientLoopEvent::Resize(cols, rows, w, h, exact));
        }
        let entity = cx.entity();
        let text_input = !self.command_keys.load(std::sync::atomic::Ordering::Acquire);
        let focus = self.focus.clone();
        let frame = self.frame.clone();
        let marked = self.marked.clone();
        let light = self.light;
        let images = self.images.visible.clone();
        let root = div()
            .size_full()
            .overflow_hidden()
            .relative()
            .bg(rgb(paint::background(light)))
            .text_color(rgb(paint::foreground(light)));
        if let Some(error) = &self.error {
            return root.child(
                div()
                    .absolute()
                    .p_4()
                    .child(format!("会话连接已结束：{error}")),
            );
        }
        let mut terminal = div()
            .absolute()
            .size_full()
            .track_focus(&self.focus)
            .on_drop(cx.listener(|view, paths: &gpui::ExternalPaths, _, _| {
                let _ = view
                    .input
                    .send(ClientLoopEvent::DesktopDrop(paths.paths().to_vec()));
            }))
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_scroll_wheel(cx.listener(Self::scroll));
        for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            terminal = terminal
                .on_mouse_down(button, cx.listener(Self::mouse_down))
                .on_mouse_up(button, cx.listener(Self::mouse_up))
                .on_mouse_up_out(button, cx.listener(Self::mouse_up));
        }
        if frame.is_none() {
            terminal = terminal.child(div().absolute().p_4().child("正在连接会话…"));
        }
        root.child(
            terminal.child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, cx| {
                        if text_input {
                            window.handle_input(
                                &focus,
                                ElementInputHandler::new(bounds, entity),
                                cx,
                            );
                        }
                        if let Some(frame) = frame {
                            paint::frame(&frame, &marked, &images, light, bounds, window, cx);
                        }
                    },
                )
                .size_full(),
            ),
        )
        .children(self.panels.elements())
    }
}
