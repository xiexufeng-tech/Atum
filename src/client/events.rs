// Modified for the Atum desktop client.
use super::*;

/// Internal events for the client event loop.
pub(super) enum ClientLoopEvent {
    DesktopPasteImage,
    DesktopChatFocus {
        endpoint_id: endpoint::ClientEndpointId,
        pane_id: String,
        binding: String,
    },
    DesktopChatControl {
        endpoint_id: endpoint::ClientEndpointId,
        pane_id: String,
        binding: String,
        action: super::chat_controls::ChatControlAction,
    },
    DesktopChatSend {
        endpoint_id: endpoint::ClientEndpointId,
        request: crate::protocol::CodexChatSubmit,
    },
    DesktopDrop(Vec<std::path::PathBuf>),
    DesktopInput(crate::raw_input::RawInputEvent),
    #[cfg(unix)]
    StdinInput(Vec<u8>),
    #[cfg(unix)]
    PixelMouse(Vec<u8>, crate::input::mouse::HostGeometry),
    #[cfg(unix)]
    DirectGraphicsResponse(direct_graphics::Response),
    #[cfg(windows)]
    StdinEvents(Vec<crate::protocol::ClientInputEvent>),
    #[cfg(windows)]
    NotificationActivated(shell::ClientSystemNotificationTarget),
    Resize(u16, u16, u32, u32, bool),
    TerminalUnavailable(io::Error),
    ServerMessage {
        endpoint_id: endpoint::ClientEndpointId,
        generation: u64,
        message: Box<ServerMessage>,
    },
    ServerDisconnected {
        endpoint_id: endpoint::ClientEndpointId,
        generation: u64,
    },
    EndpointSupervisor(endpoint::EndpointSupervisorEvent),
    EndpointCatalog(Result<Vec<endpoint::SavedSshEndpoint>, String>),
    HostPower(crate::platform::HostPowerEvent),
    ActivateEndpoint {
        endpoint_id: endpoint::ClientEndpointId,
        target: Option<shell::ClientEndpointFocusTarget>,
        /// A superseded handoff deliberately starts a fresh target-on epoch even when source and
        /// latest target have the same identity after restoration.
        force: bool,
    },
    Timer,
}
