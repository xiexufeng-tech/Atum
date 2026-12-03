//! Read visible messages from native transcripts previously bound to Atum.
//! The persistent index contains source locations, never a copy of the conversation.
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::codex_transcript::{self, ChatMessage, ChatProvider, ChatRole};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HistorySession {
    pub provider: String,
    pub session_id: String,
}

pub use crate::codex_transcript::ChatImage as HistoryImage;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HistoryMessage {
    /// Opaque, session-scoped native record identity. Also accepted as a before cursor.
    pub id: String,
    pub role: String,
    pub text: String,
    pub images: Vec<HistoryImage>,
}

impl HistoryMessage {
    pub(crate) fn from_chat(id: String, message: ChatMessage) -> Self {
        Self {
            id,
            role: match message.role {
                ChatRole::User => "user",
                ChatRole::Assistant => "assistant",
                ChatRole::Activity => "activity",
            }
            .into(),
            text: message.text,
            images: message.images,
        }
    }

    pub(crate) fn into_chat(self) -> ChatMessage {
        ChatMessage {
            role: match self.role.as_str() {
                "user" => ChatRole::User,
                "assistant" => ChatRole::Assistant,
                _ => ChatRole::Activity,
            },
            text: self.text,
            images: self.images,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HistoryPage {
    pub provider: String,
    pub session_id: String,
    /// Oldest to newest within this page.
    pub messages: Vec<HistoryMessage>,
    /// Supply this as before to retrieve the preceding page.
    pub next_cursor: Option<String>,
}

#[derive(Debug)]
pub enum HistoryError {
    InvalidInput(String),
    NotFound,
    HistoryUnavailable,
    CursorExpired,
    Io(io::Error),
}

impl fmt::Display for HistoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(message) => f.write_str(message),
            Self::NotFound => f.write_str("session is absent from the history index"),
            Self::HistoryUnavailable => f.write_str("native transcript is unavailable"),
            Self::CursorExpired => f.write_str("cursor is no longer part of this conversation"),
            Self::Io(error) => error.fmt(f),
        }
    }
}
impl std::error::Error for HistoryError {}
impl From<io::Error> for HistoryError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<rusqlite::Error> for HistoryError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Io(io::Error::other(e))
    }
}

fn index_path() -> PathBuf {
    crate::config::state_dir().join("chat-history.sqlite")
}

fn open_index(path: &Path, create: bool) -> Result<Option<Connection>, HistoryError> {
    if create {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("invalid index directory"))?;
        std::fs::create_dir_all(parent)?;
        match crate::platform::create_private_state_file(path) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    } else if !path.try_exists()? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(std::time::Duration::from_secs(2))?;
    // Idempotent initialization also handles another process opening a newly created file.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS sources(
            provider TEXT NOT NULL, session TEXT NOT NULL, path BLOB NOT NULL, cwd BLOB,
            PRIMARY KEY(provider, session)
        );
        CREATE TABLE IF NOT EXISTS bindings(
            binding TEXT PRIMARY KEY, provider TEXT NOT NULL, session TEXT NOT NULL
        );",
    )?;
    Ok(Some(db))
}

fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect()
    }
    #[cfg(not(windows))]
    {
        path.as_os_str().as_encoded_bytes().to_vec()
    }
}
fn decode_path(bytes: Vec<u8>) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(std::ffi::OsString::from_vec(bytes).into())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        if bytes.len() % 2 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid indexed path",
            ));
        }
        let wide: Vec<_> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        Ok(std::ffi::OsString::from_wide(&wide).into())
    }
    #[cfg(not(any(windows, unix)))]
    {
        String::from_utf8(bytes)
            .map(PathBuf::from)
            .map_err(io::Error::other)
    }
}

/// Called once after a provider binds its native file, and again if that file changes.
pub(crate) fn remember(
    provider: ChatProvider,
    id: &str,
    binding: &str,
    path: &Path,
    cwd: Option<&Path>,
) -> Result<(), HistoryError> {
    remember_in(&index_path(), provider, id, binding, path, cwd)
}
fn remember_in(
    index: &Path,
    provider: ChatProvider,
    id: &str,
    binding: &str,
    path: &Path,
    cwd: Option<&Path>,
) -> Result<(), HistoryError> {
    if !provider.matches_source(path, id) {
        return Err(HistoryError::HistoryUnavailable);
    }
    let mut db = open_index(index, true)?.ok_or(HistoryError::HistoryUnavailable)?;
    let tx = db.transaction()?;
    tx.execute("INSERT INTO sources(provider,session,path,cwd) VALUES (?1,?2,?3,?4)
        ON CONFLICT(provider,session) DO UPDATE SET path=excluded.path,cwd=COALESCE(excluded.cwd,sources.cwd)",
        params![provider.key(),id,path_bytes(path),cwd.map(path_bytes)])?;
    tx.execute(
        "INSERT OR REPLACE INTO bindings(binding,provider,session) VALUES (?1,?2,?3)",
        params![binding, provider.key(), id],
    )?;
    tx.commit()?;
    Ok(())
}

fn session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistorySession> {
    Ok(HistorySession {
        provider: row.get(0)?,
        session_id: row.get(1)?,
    })
}

/// All native sessions observed by this Atum profile, including stopped sessions.
pub fn list() -> Result<Vec<HistorySession>, HistoryError> {
    let Some(db) = open_index(&index_path(), false)? else {
        return Ok(Vec::new());
    };
    let mut query = db.prepare("SELECT provider,session FROM sources ORDER BY provider,session")?;
    let sessions = query
        .query_map([], session_row)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(sessions)
}

pub(crate) fn for_binding(binding: &str) -> Result<HistorySession, HistoryError> {
    let db = open_index(&index_path(), false)?.ok_or(HistoryError::NotFound)?;
    db.query_row(
        "SELECT provider,session FROM bindings WHERE binding=?1",
        [binding],
        session_row,
    )
    .optional()?
    .ok_or(HistoryError::NotFound)
}

/// Read a page ending before the given message, or the latest page when before is absent.
pub fn read(
    provider: &str,
    session_id: &str,
    before: Option<&str>,
    limit: usize,
) -> Result<HistoryPage, HistoryError> {
    read_in(&index_path(), provider, session_id, before, limit)
}
fn read_in(
    index: &Path,
    provider: &str,
    id: &str,
    before: Option<&str>,
    limit: usize,
) -> Result<HistoryPage, HistoryError> {
    if !(1..=1000).contains(&limit) {
        return Err(HistoryError::InvalidInput(
            "limit must be between 1 and 1000".into(),
        ));
    }
    let provider = ChatProvider::from_key(provider)
        .ok_or_else(|| HistoryError::InvalidInput("unknown provider".into()))?;
    if !codex_transcript::valid_session_id(id) {
        return Err(HistoryError::InvalidInput(
            "invalid native session ID".into(),
        ));
    }
    let db = open_index(index, false)?.ok_or(HistoryError::NotFound)?;
    let (path, cwd): (Vec<u8>, Option<Vec<u8>>) = db
        .query_row(
            "SELECT path,cwd FROM sources WHERE provider=?1 AND session=?2",
            params![provider.key(), id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(HistoryError::NotFound)?;
    drop(db);
    let path = decode_path(path)?;
    let cwd = cwd.map(decode_path).transpose()?;
    let path = provider
        .locate_history(&path, id)
        .ok_or(HistoryError::HistoryUnavailable)?;
    codex_transcript::history::read(provider, id, &path, cwd.as_deref(), before, limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::fs::OpenOptions;
    use std::io::Write;

    const ID: &str = "12345678-1234-1234-1234-123456789abc";
    const ID2: &str = "87654321-1234-1234-1234-123456789abc";

    fn append(path: &Path, record: &Value) {
        writeln!(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap(),
            "{record}"
        )
        .unwrap();
    }

    fn codex_header(path: &Path, id: &str) {
        append(
            path,
            &json!({"type":"session_meta","payload":{"id":id,"source":"cli"}}),
        );
    }

    fn codex_text(path: &Path, kind: &str, text: &str) {
        append(
            path,
            &json!({"type":"event_msg","payload":{"type":kind,"message":text}}),
        );
    }

    #[test]
    fn native_history_pages_survive_append_archive_and_index_reopen() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/2026/12/03");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("rollout-date-{ID}.jsonl"));
        let index = root.path().join("index.sqlite");
        codex_header(&path, ID);
        codex_text(&path, "user_message", "earliest");
        let full = "原文".repeat(40_000);
        codex_text(&path, "agent_message", &full);
        for _ in 0..145 {
            codex_text(&path, "user_message", "identical");
        }
        remember_in(&index, ChatProvider::Codex, ID, "binding", &path, None).unwrap();
        let read = |cursor: Option<&str>| read_in(&index, "codex", ID, cursor, 100);
        let latest = read(None).unwrap();
        assert_eq!(latest.messages.len(), 100);
        assert_ne!(latest.messages[0].id, latest.messages[1].id);
        codex_text(&path, "user_message", "new turn");
        let older = read(latest.next_cursor.as_deref()).unwrap();
        assert_eq!(older.messages.len(), 47);
        assert_eq!(older.messages[0].text, "earliest");
        assert_eq!(older.messages[1].text, full);
        assert!(older.next_cursor.is_none());
        let archive = root.path().join("archived_sessions");
        std::fs::create_dir(&archive).unwrap();
        let moved = archive.join(path.file_name().unwrap());
        std::fs::rename(path, &moved).unwrap();
        assert_eq!(read(latest.next_cursor.as_deref()).unwrap(), older);
        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&moved)
            .unwrap();
        codex_header(&moved, ID);
        codex_text(&moved, "user_message", "replacement");
        assert!(matches!(
            read(latest.next_cursor.as_deref()),
            Err(HistoryError::CursorExpired)
        ));
        std::fs::remove_file(moved).unwrap();
        assert!(matches!(read(None), Err(HistoryError::HistoryUnavailable)));
        assert!(matches!(
            read_in(&index, "codex", ID2, None, 1),
            Err(HistoryError::NotFound)
        ));
    }

    #[test]
    fn deep_rollback_restores_exact_text_and_invalidates_removed_cursor() {
        let root = tempfile::tempdir().unwrap();
        let index = root.path().join("index.sqlite");
        let path = root.path().join(format!("rollout-date-{ID}.jsonl"));
        codex_header(&path, ID);
        for i in 0..127 {
            codex_text(&path, "user_message", &format!("turn {i}"));
            codex_text(&path, "agent_message", &format!("answer {i}"));
        }
        remember_in(&index, ChatProvider::Codex, ID, "binding", &path, None).unwrap();
        let read = |before: Option<&str>| read_in(&index, "codex", ID, before, 4);
        let latest = read(None).unwrap();
        append(
            &path,
            &json!({"type":"event_msg","payload":{"type":"thread_rolled_back","num_turns":125}}),
        );
        let retained = read(None).unwrap();
        assert_eq!(
            retained
                .messages
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            ["turn 0", "answer 0", "turn 1", "answer 1"]
        );
        assert!(matches!(
            read(latest.next_cursor.as_deref()),
            Err(HistoryError::CursorExpired)
        ));
    }

    #[test]
    fn claude_rewinds_past_live_ancestry_and_rejects_foreign_and_private_events() {
        let root = tempfile::tempdir().unwrap();
        let index = root.path().join("index.sqlite");
        let path = root.path().join(format!("{ID}.jsonl"));
        let user = |id: &str, n: usize, parent: Option<String>| json!({"sessionId":id,"type":"user","uuid":format!("u{n}"),"parentUuid":parent,"message":{"role":"user","content":format!("user {n}")}});
        let mut file = std::fs::File::create(&path).unwrap();
        for i in 0..520_usize {
            writeln!(
                file,
                "{}",
                user(ID, i, i.checked_sub(1).map(|n| format!("u{n}")))
            )
            .unwrap();
        }
        writeln!(file, "{}", user(ID, 521, Some("u1".into()))).unwrap();
        writeln!(file, "{}", user(ID2, 522, None)).unwrap();
        let mut private = user(ID, 523, None);
        private["isSidechain"] = true.into();
        writeln!(file, "{private}").unwrap();
        remember_in(&index, ChatProvider::Claude, ID, "binding", &path, None).unwrap();
        let page = read_in(&index, "claude", ID, None, 2).unwrap();
        assert_eq!(
            page.messages
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            ["user 1", "user 521"]
        );
        let older = read_in(&index, "claude", ID, page.next_cursor.as_deref(), 2).unwrap();
        assert_eq!(older.messages[0].text, "user 0");
    }

    #[test]
    fn antigravity_history_preserves_attachments_and_excludes_runtime_metadata() {
        let root = tempfile::tempdir().unwrap();
        let dir = root
            .path()
            .join("brain")
            .join(ID)
            .join(".system_generated/logs");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("transcript_full.jsonl");
        let index = root.path().join("index.sqlite");
        append(
            &path,
            &json!({"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<USER_REQUEST>Visible</USER_REQUEST><ADDITIONAL_METADATA>private</ADDITIONAL_METADATA>","media":[{"mime_type":"image/png","uri":"unavailable"}]}),
        );
        append(
            &path,
            &json!({"source":"SYSTEM","type":"CHECKPOINT","content":"private"}),
        );
        let full = "answer".repeat(20000);
        append(
            &path,
            &json!({"source":"MODEL","type":"PLANNER_RESPONSE","content":full,"status":"DONE","step_index":2}),
        );
        remember_in(
            &index,
            ChatProvider::Antigravity,
            ID,
            "binding",
            &path,
            None,
        )
        .unwrap();
        let page = read_in(&index, "antigravity", ID, None, 5).unwrap();
        assert_eq!(page.messages.len(), 2);
        assert_eq!(page.messages[0].text, "Visible");
        assert_eq!(page.messages[0].images.len(), 1);
        assert_eq!(page.messages[1].text, full);
    }
}
