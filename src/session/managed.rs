//! Private paths and process lifetime for detached agent sessions.
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::server::shutdown::{ServerStop, ShutdownReason};
#[cfg(unix)]
use crate::server::socket_paths;

pub(crate) const SESSION_ENV_VAR: &str = "ATUM_MANAGED_AGENT_SESSION";
pub(crate) const START_MARKER: &str = "enabled";
pub(crate) const PUBLISHED_MARKER: &str = "published";
pub(crate) const DAEMON_LOCK: &str = "daemon.lock";
pub(crate) const COMMAND_LOCK: &str = "session.lock";

pub(crate) fn sessions_dir() -> PathBuf {
    crate::config::state_dir().join("agents")
}

pub(crate) fn valid_id(name: &str) -> bool {
    name.strip_prefix("agent-").is_some_and(|suffix| {
        suffix.len() == 12 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

pub(crate) fn socket_path(dir: &Path, _id: &str) -> PathBuf {
    let path = dir.join("s.sock");
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        // macOS has 104 bytes for sun_path, including the NUL terminator.
        if socket_paths::derive_client_socket_from_api_socket(&path)
            .as_os_str()
            .as_bytes()
            .len()
            >= 104
        {
            return Path::new("/tmp").join(format!("atum-{_id}")).join("s.sock");
        }
    }
    path
}

pub(crate) fn external_socket_dir<'a>(dir: &Path, socket: &'a Path) -> Option<&'a Path> {
    socket.parent().filter(|parent| *parent != dir)
}

pub(crate) struct DaemonLease {
    dir: PathBuf,
    socket: PathBuf,
    lease: Option<File>,
    orphaned: Arc<AtomicBool>,
}

impl DaemonLease {
    pub(crate) fn acquire(stop: &ServerStop) -> io::Result<Option<Self>> {
        let Some(id) = super::active_name().filter(|name| {
            valid_id(name) && std::env::var(SESSION_ENV_VAR).as_deref() == Ok(name.as_str())
        }) else {
            return Ok(None);
        };
        let dir = std::path::absolute(sessions_dir())?.join(&id);
        let socket = socket_path(&dir, &id);
        if crate::api::socket_path() != socket {
            return Err(io::Error::other(
                "incorrect socket for managed agent session",
            ));
        }
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join(DAEMON_LOCK))?;
        lease.try_lock().map_err(io::Error::from)?;
        if !dir.join(START_MARKER).try_exists()? || dir.join(PUBLISHED_MARKER).try_exists()? {
            return Err(io::Error::other("agent session startup was cancelled"));
        }
        let owner = File::open(dir.join(COMMAND_LOCK))?;
        let orphaned = Arc::new(AtomicBool::new(false));
        let orphan_flag = orphaned.clone();
        let published = dir.join(PUBLISHED_MARKER);
        let stop = stop.clone();
        // Kernel locks release even if the CLI is killed. Once the creator
        // leaves, only a published session is allowed to outlive it.
        crate::thread_spawn::spawn_named("atum-agent-launch-owner", move || {
            let publication = owner.lock_shared().and_then(|()| published.try_exists());
            if !matches!(publication, Ok(true)) {
                orphan_flag.store(matches!(publication, Ok(false)), Ordering::Release);
                stop.request(ShutdownReason::ApiStop {
                    caller: Some("agent launcher exited".into()),
                });
            }
        })?;
        Ok(Some(Self {
            dir,
            socket,
            lease: Some(lease),
            orphaned,
        }))
    }
}

impl Drop for DaemonLease {
    fn drop(&mut self) {
        if self.orphaned.load(Ordering::Acquire) {
            let _ = fs::remove_file(self.dir.join(START_MARKER));
            if let Some(short_dir) = external_socket_dir(&self.dir, &self.socket) {
                let _ = fs::remove_dir_all(short_dir);
            }
            self.lease.take();
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn long_profile_keeps_both_socket_paths_inside_the_unix_limit() {
        let dir = Path::new("/tmp").join("a".repeat(150));
        let path = socket_path(&dir, "agent-0123456789AB");
        assert_eq!(path, Path::new("/tmp/atum-agent-0123456789AB/s.sock"));
        assert!(
            socket_paths::derive_client_socket_from_api_socket(&path)
                .as_os_str()
                .len()
                < 104
        );
        assert_ne!(path, socket_path(&dir, "agent-0123456789AC"));
    }
}
