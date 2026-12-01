// Modified to share command-mode routing with the native Atum input handler.
use super::*;

impl ClientShellState {
    /// GPUI keeps the platform input method active in editable search fields and popups.
    pub(crate) fn native_command_keys(&self) -> bool {
        match self.overlay.as_ref() {
            Some(ClientShellOverlay::Help(help)) if help.search_focused => false,
            Some(ClientShellOverlay::Navigator(nav)) if nav.search_focused => false,
            None if self.popup_terminal_id.is_some() || self.popup_pending => false,
            None if self
                .copy_mode
                .as_ref()
                .is_some_and(|copy| copy.search_prompt.is_some()) =>
            {
                false
            }
            _ => self.wants_ascii_input(),
        }
    }

    fn wants_ascii_input(&self) -> bool {
        if let Some(overlay) = self.overlay.as_ref() {
            return matches!(
                overlay,
                ClientShellOverlay::ConfirmClose(_)
                    | ClientShellOverlay::Help(_)
                    | ClientShellOverlay::Navigator(_)
                    | ClientShellOverlay::WorktreeRemove(_)
                    | ClientShellOverlay::ContextMenu(_)
                    | ClientShellOverlay::GlobalMenu(_)
            );
        }
        matches!(
            self.mode,
            ClientShellMode::Prefix
                | ClientShellMode::Navigate
                | ClientShellMode::Resize
                | ClientShellMode::Copy
        )
    }

    pub(crate) fn reconcile_input_source(&mut self) {
        // Keep the platform restore token while another window has focus. Restoring
        // through a global key injection is only safe after this client regains focus.
        if self.outer_focused == Some(false) {
            return;
        }
        let desired = self.config.switch_ascii_input_source_in_prefix && self.wants_ascii_input();
        if desired != self.ascii_input_source_active {
            self.ascii_input_source_active = desired;
            self.pending_input_source_changes.push(desired);
        }
    }

    pub(crate) fn take_input_source_changes(&mut self) -> Vec<bool> {
        std::mem::take(&mut self.pending_input_source_changes)
    }
}

#[cfg(test)]
mod native_input_tests {
    use super::*;

    #[test]
    fn prefix_commands_bypass_ime_but_focused_search_accepts_composition() {
        let config = ClientShellConfig::from_config(&crate::config::Config::default());
        let mut shell = ClientShellState::new(config);
        assert!(!shell.native_command_keys());
        shell.mode = ClientShellMode::Prefix;
        assert!(shell.native_command_keys());
        shell.overlay = Some(ClientShellOverlay::Help(ClientHelpOverlay {
            query: Default::default(),
            search_focused: true,
            scroll: 0,
        }));
        assert!(!shell.native_command_keys());
    }
}
