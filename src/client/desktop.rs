//! GPUI runs on the main thread. The session client owns a separate Tokio loop.
mod chat;
mod images;
mod input;
mod paint;
mod view;

use std::cell::OnceCell;
use std::io;
use std::sync::{Arc, Mutex};

pub(crate) use chat::DesktopChatPanel;

use super::ClientLoopEvent;
use crate::protocol::FrameData;
use gpui::{point, px, size, App, AppContext, Application, Bounds, WindowBounds, WindowOptions};
use tokio::sync::mpsc;

#[cfg(target_os = "macos")]
gpui::actions!(atum, [Quit]);

const APP_NAME: &str = if cfg!(all(target_os = "macos", debug_assertions)) {
    "Dtum"
} else {
    "Atum"
};

const CELL_WIDTH: f32 = 9.;
const CELL_HEIGHT: f32 = 20.;
type Geometry = (u16, u16, u32, u32, bool);

enum Effect {
    Paint,
    Clipboard(String),
    Title(String),
    Theme(Option<bool>),
    AsciiInput(bool),
    ChooseChatOption {
        target: chat::Target,
        question_id: String,
        option: usize,
    },
    ChatSubmitResult {
        endpoint_id: crate::client::endpoint::ClientEndpointId,
        result: crate::protocol::CodexChatResult,
    },
    End(io::Result<()>),
}

pub(crate) struct Host {
    pub(super) initial_geometry: Geometry,
    command_keys: Arc<std::sync::atomic::AtomicBool>,
    input: Mutex<Option<mpsc::UnboundedReceiver<ClientLoopEvent>>>,
    latest: Arc<Mutex<Option<super::frame_output::ComposedFrame>>>,
    effects: mpsc::UnboundedSender<Effect>,
}

static NATIVE_PROCESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(super) fn is_native() -> bool {
    NATIVE_PROCESS.load(std::sync::atomic::Ordering::Acquire)
}

thread_local! { static HOST: OnceCell<Arc<Host>> = const { OnceCell::new() }; }

pub(crate) fn current() -> Option<Arc<Host>> {
    HOST.with(|slot| slot.get().cloned())
}

impl Host {
    pub(super) fn forward_input(&self, tx: mpsc::Sender<ClientLoopEvent>) {
        let mut rx = self
            .input
            .lock()
            .unwrap()
            .take()
            .expect("one native client input receiver");
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                if tx.send(event).await.is_err() {
                    return;
                }
            }
            let _ = tx
                .send(ClientLoopEvent::TerminalUnavailable(io::Error::other(
                    "window closed",
                )))
                .await;
        });
    }

    pub(super) fn present(&self, frame: super::frame_output::ComposedFrame) -> bool {
        let previous = self.latest.lock().unwrap().replace(frame);
        previous.is_some() || self.effects.send(Effect::Paint).is_ok()
    }

    pub(crate) fn clipboard(&self, bytes: &[u8]) -> bool {
        std::str::from_utf8(bytes)
            .is_ok_and(|s| self.effects.send(Effect::Clipboard(s.to_owned())).is_ok())
    }

    pub(super) fn set_theme(&self, config: &crate::config::ThemeConfig) {
        let name = crate::config::canonical_theme_name(config.name.as_deref().unwrap_or("atum"));
        let light = if config.auto_switch || name == Some("terminal") {
            None
        } else {
            Some(matches!(
                name,
                Some(
                    "atum-light"
                        | "catppuccin-latte"
                        | "tokyo-night-day"
                        | "gruvbox-light"
                        | "one-light"
                        | "solarized-light"
                        | "kanagawa-lotus"
                        | "rose-pine-dawn"
                )
            ))
        };
        let _ = self.effects.send(Effect::Theme(light));
    }

    pub(super) fn command_keys(&self, active: bool) {
        self.command_keys
            .store(active, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn choose_chat_option(
        &self,
        endpoint_id: crate::client::endpoint::ClientEndpointId,
        pane_id: String,
        binding: String,
        question_id: String,
        option: usize,
    ) {
        let _ = self.effects.send(Effect::ChooseChatOption {
            target: chat::Target {
                endpoint_id,
                pane_id,
                binding,
            },
            question_id,
            option,
        });
    }

    pub(super) fn chat_submit_result(
        &self,
        endpoint_id: crate::client::endpoint::ClientEndpointId,
        result: crate::protocol::CodexChatResult,
    ) {
        let _ = self.effects.send(Effect::ChatSubmitResult {
            endpoint_id,
            result,
        });
    }

    pub(super) fn ascii_input(&self, enabled: bool) {
        let _ = self.effects.send(Effect::AsciiInput(enabled));
    }

    pub(super) fn title(&self, title: String) {
        let _ = self.effects.send(Effect::Title(title));
    }
}

fn geometry(s: gpui::Size<gpui::Pixels>) -> Geometry {
    let columns = (f32::from(s.width) / CELL_WIDTH).floor().clamp(1., 1000.) as u16;
    let rows = (f32::from(s.height) / CELL_HEIGHT).floor().clamp(1., 1000.) as u16;
    (columns, rows, CELL_WIDTH as u32, CELL_HEIGHT as u32, true)
}

pub(super) fn open() -> io::Result<()> {
    NATIVE_PROCESS.store(true, std::sync::atomic::Ordering::Release);
    let result = Arc::new(Mutex::new(None));
    let launch_result = result.clone();
    Application::new().run(move |cx: &mut App| {
        #[cfg(target_os = "macos")]
        {
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.bind_keys([gpui::KeyBinding::new("cmd-q", Quit, None)]);
            cx.set_menus(vec![gpui::Menu {
                name: APP_NAME.into(),
                items: vec![gpui::MenuItem::action(format!("Quit {APP_NAME}"), Quit)],
            }]);
        }
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let bounds = Bounds::centered(None, size(px(1080.), px(680.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(420.), px(260.))),
            ..Default::default()
        };
        match cx.open_window(options, |window, cx| {
            window.set_window_title(APP_NAME);
            cx.new(|cx| view::Desktop::new(window, cx))
        }) {
            Ok(_) => cx.activate(true),
            Err(error) => {
                *launch_result.lock().unwrap() = Some(io::Error::other(error.to_string()));
                cx.quit();
            }
        }
    });
    let error = result.lock().unwrap().take();
    error.map_or(Ok(()), Err)
}
