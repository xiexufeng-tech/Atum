//! One dedicated, detached server per managed agent. The session lock serializes
//! operations across CLI processes. The daemon holds a separate lifetime lock.
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Error;
use crate::api::client::{ApiClient, ConnectionTarget};
use crate::server::{autodetect, socket_paths};
use crate::session::{self, managed};

const START_STOP_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(40);

#[derive(Serialize, Deserialize)]
struct ChatIdentity {
    binding: String,
    native_session_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    id: String,
    agent: String,
    cwd: PathBuf,
    pane_id: Option<String>,
    stopped: bool,
    /// Last native conversation observed by a client. Absent in older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chat_identity: Option<ChatIdentity>,
    cached_status: Option<Value>,
}

pub(crate) struct Session {
    record: Record,
    dir: PathBuf,
    socket: PathBuf,
    lock: Option<File>,
    unpublished: bool,
}

impl Session {
    pub(crate) fn create(agent: &str, cwd: &Path, executable: &Path) -> Result<Self, Error> {
        let root = std::path::absolute(managed::sessions_dir())?;
        fs::create_dir_all(&root)?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("agent-").rand_bytes(12);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir_in(&root)?;
        let id = dir.path().file_name().unwrap().to_str().unwrap().to_owned();
        let socket = managed::socket_path(dir.path(), &id);
        let lock = create_lock(dir.path(), managed::COMMAND_LOCK)?;
        lock.lock()?;
        create_lock(dir.path(), managed::DAEMON_LOCK)?;
        File::create_new(dir.path().join(managed::START_MARKER))?;
        if let Some(short_dir) = managed::external_socket_dir(dir.path(), &socket) {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(short_dir)?;
        }
        let mut session = Self {
            record: Record {
                id,
                agent: agent.to_owned(),
                cwd: cwd.to_owned(),
                pane_id: None,
                stopped: false,
                chat_identity: None,
                cached_status: None,
            },
            dir: dir.keep(),
            socket,
            lock: Some(lock),
            unpublished: true,
        };
        session.save()?;
        if let Err(mut err) = session.start_daemon(executable) {
            if let Err(cleanup) = session.stop() {
                err.message.push_str(&format!(
                    "; cleanup of {} failed: {}",
                    session.id(),
                    cleanup.message
                ));
            }
            return Err(err);
        }
        Ok(session)
    }

    fn start_daemon(&self, executable: &Path) -> Result<(), Error> {
        let mut command = autodetect::build_server_daemon_command(std::path::absolute(executable)?);
        self.configure_command(&mut command)?;
        crate::platform::launch_server_daemon_command(&mut command)
            .map_err(|err| Error::new("agent_server_start_failed", err.to_string()))?;
        let client_socket = socket_paths::derive_client_socket_from_api_socket(&self.socket);
        autodetect::wait_for_server_socket(&client_socket, START_STOP_TIMEOUT).map_err(|err| {
            Error::new(
                "agent_server_start_failed",
                format!(
                    "Agent server {} did not become ready: {}",
                    self.id(),
                    err.kind()
                ),
            )
        })?;
        Ok(())
    }

    pub(crate) fn open(id: &str) -> Result<Self, Error> {
        let missing = || Error::new("session_not_found", format!("Unknown agent session: {id}"));
        if !managed::valid_id(id) {
            return Err(missing());
        }
        let dir = std::path::absolute(managed::sessions_dir())?.join(id);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join(managed::COMMAND_LOCK))
            .map_err(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    missing()
                } else {
                    err.into()
                }
            })?;
        lock.lock()?;
        if !dir.join(managed::PUBLISHED_MARKER).try_exists()? {
            return Err(missing());
        }
        let record: Record = serde_json::from_reader(File::open(dir.join("record.json"))?)
            .map_err(io::Error::from)?;
        // Match the stored spelling even on case-insensitive filesystems.
        if record.id != id {
            return Err(missing());
        }
        Ok(Self {
            record,
            socket: managed::socket_path(&dir, id),
            dir,
            lock: Some(lock),
            unpublished: false,
        })
    }

    pub(crate) fn id(&self) -> &str {
        &self.record.id
    }

    pub(crate) fn provider(&self) -> &str {
        &self.record.agent
    }

    pub(crate) fn cwd(&self) -> &Path {
        &self.record.cwd
    }

    pub(crate) fn pane_id(&self) -> Option<&str> {
        self.record.pane_id.as_deref()
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.record.stopped
    }

    pub(crate) fn client(&self) -> ApiClient {
        ApiClient::for_target(ConnectionTarget::SocketPath(self.socket.clone()))
    }

    fn configure_command(&self, command: &mut Command) -> io::Result<()> {
        // Resolve relative profile overrides against the caller's working directory
        // before starting the daemon in the requested cwd.
        for key in [
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            crate::config::CONFIG_PATH_ENV_VAR,
        ] {
            if let Some(path) = std::env::var_os(key) {
                command.env(key, std::path::absolute(path)?);
            }
        }
        for key in [
            autodetect::STARTUP_CWD_ENV_VAR,
            socket_paths::CLIENT_SOCKET_PATH_ENV_VAR,
            crate::ATUM_ENV_VAR,
            "ATUM_BIN_PATH",
            "ATUM_WORKSPACE_ID",
            "ATUM_TAB_ID",
            "ATUM_PANE_ID",
        ] {
            command.env_remove(key);
        }
        command
            .current_dir(&self.record.cwd)
            .env(session::SESSION_ENV_VAR, self.id())
            .env(managed::SESSION_ENV_VAR, self.id())
            .env(crate::api::SOCKET_PATH_ENV_VAR, &self.socket);
        Ok(())
    }

    pub(crate) fn running(&self) -> Result<bool, Error> {
        // Socket names can outlive a crash. Require the dedicated daemon's
        // lifetime lock before sending anything to an endpoint at that path.
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.dir.join(managed::DAEMON_LOCK))?;
        match lease.try_lock_shared() {
            Ok(()) => return Ok(false),
            Err(TryLockError::Error(err)) => return Err(err.into()),
            Err(TryLockError::WouldBlock) => {}
        }
        match crate::ipc::connect_local_stream(&self.socket) {
            Ok(_) => Ok(true),
            Err(err) if crate::cli::server_not_running_error(&err) => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    pub(crate) fn activate(&mut self, pane_id: &str) -> Result<(), Error> {
        self.record.pane_id = Some(pane_id.to_owned());
        self.save()
    }

    pub(crate) fn publish(&mut self) -> Result<(), Error> {
        File::create_new(self.dir.join(managed::PUBLISHED_MARKER))?;
        self.unpublished = false;
        Ok(())
    }

    pub(crate) fn chat_binding(&self) -> Option<&str> {
        self.record
            .chat_identity
            .as_ref()
            .map(|chat| chat.binding.as_str())
    }

    pub(crate) fn native_id_for_binding(&self, binding: &str) -> Option<&str> {
        self.record
            .chat_identity
            .as_ref()
            .filter(|chat| chat.binding == binding)?
            .native_session_id
            .as_deref()
    }

    pub(crate) fn cache_binding(
        &mut self,
        binding: &str,
        native: Option<&str>,
    ) -> Result<(), Error> {
        if self.chat_binding() != Some(binding)
            || (native.is_some() && self.native_id_for_binding(binding) != native)
        {
            self.record.chat_identity = Some(ChatIdentity {
                binding: binding.to_owned(),
                native_session_id: native.map(str::to_owned),
            });
            self.save()?;
        }
        Ok(())
    }

    pub(crate) fn cached_status(&self) -> Option<&Value> {
        self.record.cached_status.as_ref()
    }

    pub(crate) fn cache_status(&mut self, status: Value) -> Result<(), Error> {
        self.record.cached_status = Some(status);
        self.save()
    }

    fn save(&self) -> Result<(), Error> {
        // The lock is a separate, stable inode. Replacing metadata cannot let
        // another writer slip in or expose a partially written reply.
        let mut temp = tempfile::NamedTempFile::new_in(&self.dir)?;
        serde_json::to_writer(&mut temp, &self.record).map_err(io::Error::from)?;
        temp.as_file().sync_all()?;
        temp.persist(self.dir.join("record.json"))
            .map_err(|err| err.error)?;
        Ok(())
    }

    pub(crate) fn stop(&mut self) -> Result<(), Error> {
        self.finish_stop(true)
    }

    /// A binding-specific shutdown has already been admitted by the daemon.
    /// Wait on its lifetime lease without sending another shutdown request.
    pub(crate) fn wait_for_stop(&mut self) -> Result<(), Error> {
        self.finish_stop(false)
    }

    fn finish_stop(&mut self, request_shutdown: bool) -> Result<(), Error> {
        if self.is_stopped() {
            return Ok(());
        }
        match fs::remove_file(self.dir.join(managed::START_MARKER)) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err.into()),
            _ => {}
        }
        // A delayed daemon can acquire the lease only to observe cancellation
        // and exit. An already-starting daemon might not have bound its API yet.
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.dir.join(managed::DAEMON_LOCK))?;
        let deadline = Instant::now() + START_STOP_TIMEOUT;
        loop {
            match lease.try_lock() {
                Ok(()) => break,
                Err(TryLockError::Error(err)) => return Err(err.into()),
                Err(TryLockError::WouldBlock) => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error::new(
                    "agent_server_stop_failed",
                    format!("Timed out stopping {}", self.id()),
                ));
            }
            if request_shutdown && self.running()? {
                let client = socket_paths::derive_client_socket_from_api_socket(&self.socket);
                let result = session::stop_socket_with_timeout(
                    self.socket.clone(),
                    vec![self.socket.clone(), client],
                    remaining,
                    self.id(),
                );
                if let Err(err) = result {
                    if self.running()? {
                        return Err(Error::new("agent_server_stop_failed", err));
                    }
                }
            }
            std::thread::sleep(POLL_INTERVAL.min(remaining));
        }
        if let Some(short_dir) = managed::external_socket_dir(&self.dir, &self.socket) {
            // This owner-only directory was reserved exclusively for this daemon.
            if short_dir.try_exists()? {
                fs::remove_dir_all(short_dir)?;
            }
        }
        self.record.stopped = true;
        self.save().inspect_err(|_| self.record.stopped = false)
    }
}

fn create_lock(dir: &Path, name: &str) -> io::Result<File> {
    OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(dir.join(name))
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.unpublished && self.stop().is_ok() {
            self.lock.take();
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn sdk_binding_failure_stops_unpublished_daemon_and_removes_record() {
        use interprocess::local_socket::traits::Listener as _;
        use std::io::{BufRead, BufReader, Write};

        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let dir = temp.path().join("agent-0123456789AB");
        fs::create_dir(&dir).unwrap();
        let socket = dir.join("s.sock");
        let lease = create_lock(&dir, managed::DAEMON_LOCK).unwrap();
        lease.lock().unwrap();
        let listener = crate::ipc::bind_private_local_listener(&socket).unwrap();
        let daemon = std::thread::spawn(move || {
            loop {
                let mut stream = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&mut stream).read_line(&mut line).unwrap();
                if line.is_empty() {
                    // Liveness probes do not send a request.
                    continue;
                }
                let request: Value = serde_json::from_str(&line).unwrap();
                match request["method"].as_str().unwrap() {
                    "chat.snapshot" => {
                        writeln!(stream, "{}", serde_json::json!({
                            "id": request["id"],"error":{"code":"agent_not_found","message":"exited"}
                        })).unwrap();
                    }
                    "server.stop" => {
                        writeln!(
                            stream,
                            "{}",
                            serde_json::json!({"id":request["id"],"result":{"type":"ok"}})
                        )
                        .unwrap();
                        break;
                    }
                    other => panic!("unexpected method {other}"),
                }
            }
            drop(listener);
            drop(lease);
        });
        let record = Record {
            id: "agent-0123456789AB".into(),
            agent: "codex".into(),
            cwd: dir.clone(),
            pane_id: Some("pane-1".into()),
            stopped: false,
            chat_identity: None,
            cached_status: None,
        };
        let session = Session {
            record,
            dir: dir.clone(),
            socket,
            lock: Some(create_lock(&dir, managed::COMMAND_LOCK).unwrap()),
            unpublished: true,
        };
        File::create_new(dir.join(managed::START_MARKER)).unwrap();
        let err = crate::agent::AgentClient::finish_launch(session, Default::default(), false)
            .unwrap_err();
        assert_eq!(err.code, "agent_not_found");
        daemon.join().unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn stopped_record_never_assigns_a_new_conversation_to_the_previous_binding() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        let record = Record {
            id: "agent-0123456789AB".into(),
            agent: "codex".into(),
            cwd: dir.clone(),
            pane_id: Some("pane-1".into()),
            stopped: false,
            chat_identity: None,
            cached_status: None,
        };
        let mut session = Session {
            record,
            socket: dir.join("s.sock"),
            dir: dir.clone(),
            lock: None,
            unpublished: false,
        };
        create_lock(&dir, managed::DAEMON_LOCK).unwrap();
        session.cache_binding("original", None).unwrap();
        // The provider's /new changes the binding while retaining the managed ID.
        session
            .cache_binding("replacement", Some("new-id"))
            .unwrap();
        session.stop().unwrap();
        assert_eq!(session.native_id_for_binding("original"), None);
        assert_eq!(session.native_id_for_binding("replacement"), Some("new-id"));
    }

    #[test]
    fn stop_is_idempotent_and_keeps_the_cached_reply() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        let id = "agent-0123456789AB".to_owned();
        let mut session = Session {
            record: Record {
                id: id.clone(),
                agent: "codex".into(),
                cwd: dir.clone(),
                pane_id: Some("test-pane".into()),
                stopped: false,
                chat_identity: None,
                cached_status: Some(serde_json::json!({"last_reply": "finished"})),
            },
            socket: dir.join("s.sock"),
            lock: Some(create_lock(&dir, managed::COMMAND_LOCK).unwrap()),
            dir: dir.clone(),
            unpublished: false,
        };
        create_lock(&dir, managed::DAEMON_LOCK).unwrap();
        File::create_new(dir.join(managed::START_MARKER)).unwrap();
        #[cfg(unix)]
        let _unrelated_listener = std::os::unix::net::UnixListener::bind(&session.socket).unwrap();
        assert!(!session.running().map_err(|err| err.message).unwrap());
        session.stop().map_err(|err| err.message).unwrap();
        session.stop().map_err(|err| err.message).unwrap();
        let saved: Record =
            serde_json::from_reader(File::open(dir.join("record.json")).unwrap()).unwrap();
        assert!(saved.stopped);
        assert_eq!(saved.id, id);
        assert_eq!(saved.cached_status.unwrap()["last_reply"], "finished");
        assert!(!dir.join(managed::START_MARKER).exists());
    }
}
