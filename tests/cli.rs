// Modified for Atum local endpoint selection.
#[cfg(all(unix, not(target_os = "macos")))]
pub mod support;

#[cfg(all(unix, not(target_os = "macos")))]
#[path = "cli/mod.rs"]
mod cases;

#[test]
fn inherited_herdr_pane_and_explicit_atum_socket_select_separate_endpoints() {
    use std::path::Path;
    use std::process::Command;

    #[cfg(unix)]
    let temp_dir = std::path::PathBuf::from("/tmp");
    #[cfg(not(unix))]
    let temp_dir = std::env::temp_dir();
    let base = temp_dir.join(format!("atum-cli-{}", std::process::id()));
    let app_dir = if cfg!(debug_assertions) {
        "atum-dev"
    } else {
        "atum"
    };
    let config_home = base.join("config");
    let foreign_socket = base.join("herdr.sock");
    let selected_socket = base.join("chosen.sock");
    let mut cli = Command::new(env!("CARGO_BIN_EXE_atum"));
    cli.args(["workspace", "list"])
        .env("XDG_CONFIG_HOME", &config_home)
        .env("HERDR_ENV", "1")
        .env("HERDR_BIN_PATH", "/opt/bin/herdr")
        .env("HERDR_SESSION", "foreign")
        .env("HERDR_SOCKET_PATH", &foreign_socket)
        .env_remove("ATUM_SOCKET_PATH")
        .env_remove("ATUM_CLIENT_SOCKET_PATH");
    let assert_selected = |cmd: &mut Command, path: &Path| {
        let output = cmd.output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["code"], "server_not_running");
        assert!(error["error"]["message"]
            .as_str()
            .unwrap()
            .contains(&format!("at {};", path.display())));
    };
    assert_selected(&mut cli, &config_home.join(app_dir).join("herdr.sock"));
    assert_selected(
        cli.env("ATUM_SOCKET_PATH", &selected_socket),
        &selected_socket,
    );
    assert_selected(
        cli.env_remove("ATUM_SOCKET_PATH")
            .env("HERDR_BIN_PATH", "/opt/bin/atum"),
        &foreign_socket,
    );
    assert_selected(
        cli.env("HERDR_BIN_PATH", "/opt/bin/herdr")
            .env_remove("HERDR_ENV"),
        &foreign_socket,
    );
}
