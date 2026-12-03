use serde_json::Value;
use std::process::Command;

#[test]
fn managed_commands_validate_inputs_without_starting_the_desktop_or_server() {
    let home = tempfile::tempdir().unwrap();
    let call = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_atum"))
            .current_dir(home.path())
            .env("XDG_CONFIG_HOME", home.path().join("config"))
            .env("XDG_STATE_HOME", home.path().join("state"))
            .env("ATUM_SESSION", "ignore/invalid/inherited/session")
            .arg("agent")
            .args(args)
            .output()
            .unwrap()
    };
    for (args, code) in [
        (
            vec!["run", "--agent", "claude", "--cwd", "absent"],
            "invalid_cwd",
        ),
        (vec!["run", "--agent", "codex", " "], "invalid_prompt"),
        (
            vec!["run", "--agent", "agy", "--model", ""],
            "invalid_model",
        ),
        (vec!["run", "--agent", "other"], "invalid_arguments"),
        (
            vec!["run", "--agent", "codex", "--file", "missing"],
            "invalid_attachment",
        ),
        (
            vec!["run", "--agent", "claude", "--file", "."],
            "invalid_attachment",
        ),
        (
            vec!["set", "id", "--model", "a", "--permission-mode", "default"],
            "invalid_arguments",
        ),
        (vec!["approve", "id", "--request", "r"], "invalid_arguments"),
        (vec!["send"], "invalid_arguments"),
        (vec!["status", "../default"], "session_not_found"),
        (vec!["stop", "agent-000000000000"], "session_not_found"),
    ] {
        let output = call(&args);
        assert!(!output.status.success(), "{args:?}");
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"]["code"], code, "{args:?}");
    }
    for name in ["run", "send", "status", "stop", "options", "set", "approve"] {
        let output = call(&[name, "--help"]);
        assert!(output.status.success());
        assert!(String::from_utf8(output.stdout)
            .unwrap()
            .contains(&format!("atum agent {name}")));
    }
    assert!(!home.path().join("config").exists());
}

#[cfg(unix)]
#[test]
fn missing_agent_cleans_up_its_private_daemon() {
    use std::fs;

    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config");
    let state = root.path().join("state");
    let profile = if cfg!(debug_assertions) {
        "atum-dev"
    } else {
        "atum"
    };
    fs::create_dir_all(config.join(profile)).unwrap();
    fs::write(
        config.join(profile).join("config.toml"),
        "onboarding = false\n[terminal]\ndefault_shell = \"/bin/sh\"\nshell_mode = \"non_login\"\n[update]\nversion_check = false\nmanifest_check = false\n",
    ).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_atum"))
        .current_dir(root.path())
        .env("HOME", root.path())
        .env("XDG_CONFIG_HOME", config)
        .env("XDG_STATE_HOME", &state)
        .env_remove("ATUM_CONFIG_PATH")
        .env("ATUM_SOCKET_PATH", root.path().join("unrelated.sock"))
        .env("PATH", root.path().join("empty-bin"))
        .args(["agent", "run", "--agent", "agy"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["error"]["code"], "not_installed", "{reply}");
    assert_eq!(
        state
            .join(profile)
            .join("agents")
            .read_dir()
            .unwrap()
            .count(),
        0
    );
}
