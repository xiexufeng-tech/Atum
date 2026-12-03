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
struct Record {
    id: String,
    agent: String,
    cwd: PathBuf,
    pane_id: Option<String>,
    stopped: bool,
    cached_status: Option<Value>,
}

pub(super) struct Session {
    record: Record,
    dir: PathBuf,
    socket: PathBuf,
    lock: Option<File>,
    unpublished: bool,
}

impl Session {
    pub(super) fn create(agent: &str, cwd: &Path) -> Result<Self, Error> {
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
                cached_status: None,
            },
            dir: dir.keep(),
            socket,
            lock: Some(lock),
            unpublished: true,
        };
        session.save()?;
        if let Err(mut err) = session.start_daemon() {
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

    fn start_daemon(&self) -> Result<(), Error> {
        let mut command = autodetect::build_server_daemon_command(std::env::current_exe()?);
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

    pub(super) fn open(id: &str) -> Result<Self, Error> {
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

    pub(super) fn id(&self) -> &str {
        &self.record.id
    }

    pub(super) fn pane_id(&self) -> Option<&str> {
        self.record.pane_id.as_deref()
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.record.stopped
    }

    pub(super) fn client(&self) -> ApiClient {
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

    pub(super) fn running(&self) -> Result<bool, Error> {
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

    pub(super) fn activate(&mut self, pane_id: &str) -> Result<(), Error> {
        self.record.pane_id = Some(pane_id.to_owned());
        self.save()
    }

    pub(super) fn publish(&mut self) -> Result<(), Error> {
        File::create_new(self.dir.join(managed::PUBLISHED_MARKER))?;
        self.unpublished = false;
        Ok(())
    }

    pub(super) fn cached_status(&self) -> Option<&Value> {
        self.record.cached_status.as_ref()
    }

    pub(super) fn cache_status(&mut self, status: Value) -> Result<(), Error> {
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

    pub(super) fn stop(&mut self) -> Result<(), Error> {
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
            if self.running()? {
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
