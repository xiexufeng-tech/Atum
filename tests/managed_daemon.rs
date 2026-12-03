#[cfg(unix)]
#[test]
fn daemon_exits_and_cleans_up_when_its_launcher_dies_before_publication() {
    use std::fs::{self, File};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let profile = tempfile::Builder::new()
        .prefix("am-")
        .tempdir_in("/tmp")
        .unwrap();
    let state = profile.path().join("state");
    let app = if cfg!(debug_assertions) {
        "atum-dev"
    } else {
        "atum"
    };
    let id = "agent-0123456789AB";
    let dir = state.join(app).join("agents").join(id);
    fs::create_dir_all(&dir).unwrap();
    let owner = File::create_new(dir.join("session.lock")).unwrap();
    owner.lock().unwrap();
    File::create_new(dir.join("daemon.lock")).unwrap();
    File::create_new(dir.join("enabled")).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_atum"))
        .arg("server")
        .env("XDG_CONFIG_HOME", profile.path().join("config"))
        .env("XDG_STATE_HOME", state)
        .env("ATUM_SESSION", id)
        .env("ATUM_MANAGED_AGENT_SESSION", id)
        .env("ATUM_SOCKET_PATH", dir.join("s.sock"))
        .env_remove("ATUM_CLIENT_SOCKET_PATH")
        .env_remove("ATUM_ENV")
        .env_remove("ATUM_CONFIG_PATH")
        .env_remove("ATUM_LAUNCHD_DETACH")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create(profile.path().join("daemon.stderr")).unwrap())
        .spawn()
        .unwrap();
    let ready = Instant::now() + Duration::from_secs(10);
    while !dir.join("s-client.sock").exists()
        && Instant::now() < ready
        && child.try_wait().unwrap().is_none()
    {
        std::thread::sleep(Duration::from_millis(25));
    }
    let started = dir.join("s-client.sock").exists();
    // An OS-released lock is the only signal available after a launcher is killed.
    drop(owner);
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("unpublished server survived its launcher");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(
        started,
        "managed daemon did not bind its private sockets ({status}): {}",
        fs::read_to_string(profile.path().join("daemon.stderr")).unwrap()
    );
    assert!(status.success());
    assert!(!dir.exists(), "unpublished session state was left behind");
}
