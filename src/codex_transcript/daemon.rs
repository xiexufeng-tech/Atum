//! Newer TUIs share a detached app-server. A TUI-generated user message UUID
//! links that particular client to the corresponding persisted thread item.
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[cfg(any(target_os = "macos", target_os = "linux"))]
use portable_pty::CommandBuilder;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;

use super::Process;

pub(super) const EVENTS: &str = "atum-tui-events.jsonl";
pub(super) const STATE_DB: &str = "state_5.sqlite";

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn configure(command: &mut CommandBuilder) -> Option<tempfile::TempDir> {
    if command.get_env("CODEX_TUI_RECORD_SESSION").is_some()
        || command.get_env("CODEX_TUI_SESSION_LOG_PATH").is_some()
    {
        return None;
    }
    let mut builder = tempfile::Builder::new();
    builder.prefix("atum-codex-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir().ok()?;
    let path = dir.path().canonicalize().ok()?.join(EVENTS);
    command.env("CODEX_TUI_RECORD_SESSION", "1");
    command.env("CODEX_TUI_SESSION_LOG_PATH", path);
    Some(dir)
}

#[derive(Default)]
pub(super) struct ClientLog {
    reader: Option<BufReader<File>>,
    home: Option<PathBuf>,
    message_id: Option<String>,
    bound: Option<PathBuf>,
    discard: bool,
    partial: Vec<u8>,
    position: u64,
    punched: u64,
    resumed: Option<String>,
    switched: bool,
    pub(super) switches: u64,
    waiting_for_reset: bool,
    seen_start: bool,
    thread_started: bool,
    mixed_writers: bool,
    path: Option<PathBuf>,
}

impl ClientLog {
    pub(super) fn thread_started(&self) -> bool {
        self.thread_started && !self.mixed_writers
    }

    pub(super) fn new(resumed: Option<String>) -> Self {
        Self {
            resumed,
            ..Self::default()
        }
    }

    pub(super) fn cursor(&self) -> Option<(PathBuf, u64)> {
        Some((self.path.clone()?, self.position))
    }

    pub(super) fn poll(
        &mut self,
        dir: &Path,
        process: Process,
        owned: &[PathBuf],
    ) -> Option<PathBuf> {
        if self.home.is_none() {
            self.home = owned
                .iter()
                .find(|p| p.file_name().is_some_and(|n| n == STATE_DB))
                .and_then(|p| p.parent().map(Path::to_path_buf));
        }
        if self.reader.is_none() {
            let incoming = dir.join(EVENTS);
            let mine = dir.join(format!("{}-{}.jsonl", process.pid, process.started));
            // Claim the recording already opened by this exact foreground process.
            // Later Codex instances inherit the same environment but open a fresh file.
            if owned.contains(&incoming) && !mine.exists() {
                std::fs::rename(&incoming, &mine).ok()?;
            }
            self.reader = Some(BufReader::new(File::open(&mine).ok()?));
            self.path = Some(mine);
        }
        let reader = self.reader.as_mut()?;
        // The TUI uses an append-only line writer. Limit both work per poll and
        // memory used for a single operation (large image pastes can exceed it).
        let mut budget = 4 * 1024 * 1024;
        while budget > 0 {
            let bytes = reader.fill_buf().ok()?;
            if bytes.is_empty() {
                break;
            }
            let n = bytes
                .iter()
                .position(|b| *b == b'\n')
                .map_or(bytes.len(), |i| i + 1)
                .min(budget);
            let complete = bytes[n - 1] == b'\n';
            if self.partial.len() + n > 2 * 1024 * 1024 {
                self.discard = true;
                self.partial.clear();
            }
            if !self.discard {
                self.partial.extend_from_slice(&bytes[..n]);
            }
            reader.consume(n);
            budget -= n;
            if !complete {
                continue;
            }
            if !self.discard {
                if let Ok(row) = serde_json::from_slice::<Value>(&self.partial) {
                    if row["kind"] == "session_start" {
                        // More than one TUI opened the inherited filename before
                        // it could be claimed. Never bind from mixed writers.
                        self.mixed_writers |= self.seen_start;
                        self.seen_start = true;
                        self.thread_started = false;
                        self.bound = None;
                        self.message_id = None;
                    } else if row["kind"] == "app_event"
                        && row["dir"] == "to_tui"
                        && row["variant"] == "StartupThreadStarted"
                    {
                        self.thread_started = true;
                    } else if let Some(id) = row
                        .pointer("/payload/UserTurn/client_user_message_id")
                        .and_then(Value::as_str)
                    {
                        self.message_id = Some(id.to_owned());
                        self.bound = None;
                    } else if switches_thread(&row) {
                        if row["kind"] == "new_session" {
                            self.switches += 1;
                            self.waiting_for_reset = true;
                        } else if row["variant"]
                            .as_str()
                            .is_some_and(|v| v.starts_with("ResetTranscriptForThreadSwitch"))
                        {
                            if !self.waiting_for_reset {
                                self.switches += 1;
                            }
                            self.waiting_for_reset = false;
                        }
                        self.switched = true;
                        self.message_id = None;
                        self.bound = None;
                    }
                }
            }
            self.partial.clear();
            self.discard = false;
        }
        self.position = reader.stream_position().ok()?;
        if self.position.saturating_sub(self.punched) >= 4 * 1024 * 1024 {
            // Release only filesystem blocks already consumed. The writer can
            // append concurrently, so never truncate or rewrite the file.
            let end = self.position / 65536 * 65536;
            if let Ok(file) = std::fs::OpenOptions::new()
                .write(true)
                .open(self.path.as_ref()?)
            {
                release_blocks(&file, self.punched, end);
            }
            self.punched = end;
        }
        if self.mixed_writers {
            return None;
        }
        if self.bound.is_none() {
            let home = self.home.as_ref()?;
            self.bound = if let Some(message) = self.message_id.as_deref() {
                find_rollout(home, message).ok().flatten()
            } else if !self.switched {
                rollout_for_thread(home, self.resumed.as_deref()?)
                    .ok()
                    .flatten()
            } else {
                None
            };
        }
        self.bound.clone()
    }
}

fn switches_thread(row: &Value) -> bool {
    row["kind"] == "new_session"
        || row["variant"].as_str().is_some_and(|variant| {
            matches!(
                variant,
                "NewSession"
                    | "ResumeThread"
                    | "ForkThread"
                    | "SwitchThread"
                    | "SelectAgentThread"
                    | "OpenAgentThread"
                    | "ResetTranscriptForThreadSwitch"
                    | "ResetTranscriptForThreadSwitchPreservingScreen"
            )
        })
}

pub(super) fn still_current(path: &Path, offset: u64) -> bool {
    fn inspect(path: &Path, offset: u64) -> std::io::Result<bool> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        if size == offset {
            return Ok(true);
        }
        if size < offset || size - offset > 128 * 1024 {
            return Ok(false);
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        file.take(size - offset).read_to_end(&mut bytes)?;
        if !bytes.ends_with(b"\n") {
            return Ok(false);
        }
        Ok(bytes
            .split(|c| *c == b'\n')
            .filter(|s| !s.is_empty())
            .all(|line| {
                serde_json::from_slice::<Value>(line).is_ok_and(|v| {
                    !switches_thread(&v)
                        && v["kind"] != "session_start"
                        && v.pointer("/payload/UserTurn").is_none()
                })
            }))
    }
    inspect(path, offset).unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn release_blocks(file: &File, start: u64, end: u64) {
    use std::os::fd::AsRawFd;
    let range = libc::fpunchhole_t {
        fp_flags: 0,
        reserved: 0,
        fp_offset: start as _,
        fp_length: (end - start) as _,
    };
    unsafe {
        libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &range);
    }
}

#[cfg(target_os = "linux")]
fn release_blocks(file: &File, start: u64, end: u64) {
    use std::os::fd::AsRawFd;
    unsafe {
        libc::fallocate(
            file.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            start as _,
            (end - start) as _,
        );
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn release_blocks(_file: &File, _start: u64, _end: u64) {}

fn db(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(50))?;
    Ok(conn)
}

fn find_rollout(home: &Path, message: &str) -> rusqlite::Result<Option<PathBuf>> {
    let history = db(&home.join("thread_history_1.sqlite"))?;
    let mut query = history.prepare("SELECT DISTINCT thread_id FROM thread_items WHERE item_type='userMessage' AND json_extract(item_json,'$.clientId')=?1 LIMIT 2")?;
    let mut rows = query.query([message])?;
    let Some(first) = rows.next()? else {
        return Ok(None);
    };
    let id: String = first.get(0)?;
    if rows.next()?.is_some() {
        return Ok(None);
    }
    rollout_for_thread(home, &id)
}

fn rollout_for_thread(home: &Path, id: &str) -> rusqlite::Result<Option<PathBuf>> {
    let state = db(&home.join(STATE_DB))?;
    let path: Option<String> = state
        .query_row("SELECT rollout_path FROM threads WHERE id=?1", [&id], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(path
        .map(PathBuf::from)
        .filter(|p| super::rollout::rollout_id(p) == Some(id)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    const A: &str = "019abc00-afed-7100-0000-000000000001";
    const B: &str = "019abc00-afed-7100-0000-000000000002";

    #[test]
    fn codex_splash_precedes_startup_thread_and_login() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(EVENTS);
        let mut writer = File::create(&path).unwrap();
        let process = Process {
            pid: 12,
            started: 123,
        };
        let owned = [path];
        let mut log = ClientLog::default();
        writeln!(writer, "{}", json!({"dir":"meta","kind":"session_start"})).unwrap();
        log.poll(root.path(), process, &owned);
        assert!(!log.thread_started());
        writeln!(
            writer,
            "{}",
            json!({"dir":"to_tui","kind":"app_event","variant":"StartupThreadStarted"})
        )
        .unwrap();
        log.poll(root.path(), process, &owned);
        assert!(log.thread_started());
    }

    #[test]
    fn binds_detached_daemon_to_the_tui_client_id_and_detects_pending_switches() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let state_path = home.join(STATE_DB);
        let state = Connection::open(&state_path).unwrap();
        state
            .execute_batch("CREATE TABLE threads (id TEXT, rollout_path TEXT);")
            .unwrap();
        let history = Connection::open(home.join("thread_history_1.sqlite")).unwrap();
        history
            .execute_batch(
                "CREATE TABLE thread_items(thread_id TEXT, item_type TEXT, item_json TEXT);",
            )
            .unwrap();
        let path = |id| home.join(format!("rollout-2026-12-01-{id}.jsonl"));
        for id in [A, B] {
            state
                .execute(
                    "INSERT INTO threads VALUES (?1,?2)",
                    rusqlite::params![id, path(id).to_str()],
                )
                .unwrap();
            history
                .execute(
                    "INSERT INTO thread_items VALUES (?1,'userMessage',?2)",
                    rusqlite::params![
                        id,
                        json!({"clientId": id, "content":"identical prompt"}).to_string()
                    ],
                )
                .unwrap();
        }
        let record = home.join(EVENTS);
        let mut writer = File::create(&record).unwrap();
        let mut log = ClientLog::new(Some(A.to_string()));
        let process = Process {
            pid: 12,
            started: 123,
        };
        let owned = vec![state_path, record.clone()];
        assert_eq!(log.poll(home, process, &owned), Some(path(A)));
        assert!(!record.exists());
        let (claimed, position) = log.cursor().unwrap();
        writeln!(
            writer,
            "{}",
            json!({"kind":"app_event","variant":"RefreshPluginMentions"})
        )
        .unwrap();
        assert!(still_current(&claimed, position));
        writeln!(writer, "{}", json!({"kind":"new_session"})).unwrap();
        assert!(!still_current(&claimed, position));
        assert_eq!(log.poll(home, process, &owned), None);
        let op =
            json!({"kind":"op","payload":{"UserTurn":{"client_user_message_id":B}}}).to_string();
        writer.write_all(&op.as_bytes()[..10]).unwrap();
        assert_eq!(log.poll(home, process, &owned), None);
        writeln!(writer, "{}", &op[10..]).unwrap();
        assert_eq!(log.poll(home, process, &owned), Some(path(B)));
        history
            .execute(
                "INSERT INTO thread_items VALUES (?1,'userMessage',?2)",
                rusqlite::params![A, json!({"clientId":B}).to_string()],
            )
            .unwrap();
        assert_eq!(find_rollout(home, B).unwrap(), None);
    }
}
