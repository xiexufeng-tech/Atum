use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{ChatMessage, ChatQuestion, ChatRole};

const MAX_LINE: usize = 4 * 1024 * 1024;
const MAX_BATCH: u64 = 4 * 1024 * 1024;
const MAX_MESSAGES: usize = 96;
const MAX_TEXT: usize = 48 * 1024;

pub(super) fn rollout_id(path: &Path) -> Option<&str> {
    let stem = path
        .file_name()?
        .to_str()?
        .strip_prefix("rollout-")?
        .strip_suffix(".jsonl")?;
    let (prefix, id) = stem.split_at_checked(stem.len().checked_sub(36)?)?;
    (prefix.ends_with('-') && valid_uuid(id)).then_some(id)
}

pub(super) fn valid_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, ch)| match index {
            8 | 13 | 18 | 23 => ch == b'-',
            _ => ch.is_ascii_hexdigit(),
        })
}

pub(super) fn is_rollout(path: &Path) -> bool {
    path.is_absolute() && rollout_id(path).is_some()
}

// None means the writer has not finished the header. Retry it on the next poll.
fn user_rollout(path: &Path) -> Option<bool> {
    let expected = rollout_id(path)?;
    if !path.metadata().ok()?.is_file() {
        return Some(false);
    }
    let file = File::open(path).ok()?;
    let mut line = Vec::new();
    BufReader::new(file.take(MAX_LINE as u64))
        .read_until(b'\n', &mut line)
        .ok()?;
    if !line.ends_with(b"\n") {
        return (line.len() == MAX_LINE).then_some(false);
    }
    let Ok(record) = serde_json::from_slice::<Value>(&line) else {
        return Some(false);
    };
    let meta = &record["payload"];
    // A single TUI process also owns rollout files for its subagents and guardian.
    Some(
        record["type"] == "session_meta"
            && meta["id"] == expected
            && meta["source"].is_string()
            && meta["thread_source"]
                .as_str()
                .is_none_or(|source| source == "user"),
    )
}

#[derive(Default)]
pub(super) struct Reader {
    pub(super) candidates: Vec<PathBuf>,
    hint: Option<String>,
    headers_complete: bool,
    selected: Option<(PathBuf, String)>,
    offset: u64,
    partial: Vec<u8>,
    skipping_line: bool,
    last_format: Option<bool>,
    turn_active: bool,
    current_user_confirmed: bool,
    plain_turn: bool,
    pub(super) messages: Vec<ChatMessage>,
    pub(super) questions: Vec<ChatQuestion>,
    question_call: Option<String>,
}

impl Reader {
    pub(super) fn select(&mut self, mut paths: Vec<PathBuf>, hint: Option<&str>) -> bool {
        paths.sort_unstable();
        paths.dedup();
        if self.candidates == paths && self.hint.as_deref() == hint && self.headers_complete {
            return false;
        }
        self.headers_complete = true;
        let mut eligible = Vec::new();
        for path in &paths {
            match user_rollout(path) {
                Some(true) => eligible.push(path),
                Some(false) => {}
                None => self.headers_complete = false,
            }
        }
        let selected = match (hint, eligible.as_slice()) {
            (Some(id), _) => eligible.iter().find(|p| rollout_id(p) == Some(id)).copied(),
            (None, [only]) if self.headers_complete => Some(*only),
            _ => None,
        }
        .and_then(|path| Some((path.clone(), rollout_id(path)?.to_owned())));
        self.candidates = paths;
        self.hint = hint.map(str::to_owned);
        if selected == self.selected {
            return false;
        }
        self.selected = selected;
        self.reset();
        true
    }

    fn reset(&mut self) {
        self.offset = 0;
        self.partial.clear();
        self.skipping_line = false;
        self.last_format = None;
        self.messages.clear();
        self.clear_questions();
        self.turn_active = false;
        self.current_user_confirmed = false;
        self.plain_turn = false;
    }

    pub(super) fn preview(&self) -> super::TurnPreview {
        if !self.turn_active || !self.current_user_confirmed {
            super::TurnPreview::Inactive
        } else if self.plain_turn {
            super::TurnPreview::PlainReply
        } else {
            super::TurnPreview::StatusOnly
        }
    }

    pub(super) fn id(&self) -> Option<&str> {
        self.selected.as_ref().map(|(_, id)| id.as_str())
    }

    pub(super) fn question_cursor(&self) -> Option<(PathBuf, u64)> {
        if self.questions.is_empty() || self.skipping_line || !self.partial.is_empty() {
            return None;
        }
        Some((self.selected.as_ref()?.0.clone(), self.offset))
    }

    /// Keep a byte cursor and retain unfinished records across reads. Large tool
    /// payloads are discarded without allocating their full unbounded line.
    pub(super) fn read(&mut self) -> std::io::Result<(bool, bool)> {
        let Some((path, id)) = self.selected.clone() else {
            return Ok((false, false));
        };
        let mut file = File::open(&path)?;
        let length = file.metadata()?.len();
        let truncated = length < self.offset;
        if truncated {
            self.reset();
        }
        if length == self.offset {
            return Ok((truncated, false));
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut input = file.take(MAX_BATCH);
        let mut buf = [0; 16384];
        let mut changed = truncated;
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            self.offset += n as u64;
            for part in buf[..n].split_inclusive(|b| *b == b'\n') {
                if !self.skipping_line {
                    if part.len() + self.partial.len() > MAX_LINE {
                        self.skipping_line = true;
                        self.partial.clear();
                    } else {
                        self.partial.extend_from_slice(part);
                    }
                }
                if part.ends_with(b"\n") {
                    if !self.skipping_line {
                        if let Ok(event) = serde_json::from_slice::<Value>(&self.partial) {
                            changed |= self.event(&id, &event);
                        }
                    }
                    self.partial.clear();
                    self.skipping_line = false;
                }
            }
        }
        Ok((changed, self.offset < length))
    }

    fn clear_questions(&mut self) -> bool {
        self.questions.clear();
        self.question_call.take().is_some()
    }

    fn question_event(&mut self, record: &Value) -> bool {
        let payload = &record["payload"];
        match (record["type"].as_str(), payload["type"].as_str()) {
            (Some("response_item"), Some("function_call"))
                if matches!(
                    payload["name"].as_str(),
                    Some("request_user_input" | "functions.request_user_input")
                ) =>
            {
                let Some(args) = payload["arguments"]
                    .as_str()
                    .filter(|s| s.len() <= 32 * 1024)
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                else {
                    return self.clear_questions();
                };
                self.set_questions(payload, &args)
            }
            (Some("event_msg"), Some("request_user_input")) => self.set_questions(payload, payload),
            (Some("response_item"), Some("function_call_output"))
                if self
                    .question_call
                    .as_deref()
                    .is_some_and(|id| payload["call_id"] == id) =>
            {
                self.clear_questions()
            }
            (
                Some("event_msg"),
                Some(
                    "task_started" | "turn_started" | "task_complete" | "turn_complete"
                    | "turn_aborted" | "thread_rolled_back",
                ),
            ) => self.clear_questions(),
            _ => false,
        }
    }

    fn set_questions(&mut self, payload: &Value, arguments: &Value) -> bool {
        let Some(call) = payload["call_id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 256)
        else {
            return self.clear_questions();
        };
        let Ok(mut questions) =
            serde_json::from_value::<Vec<ChatQuestion>>(arguments["questions"].clone())
        else {
            return self.clear_questions();
        };
        // The native widget accepts single-digit shortcuts. Its final optional
        // "None of the above" row is discovered on the live screen.
        if questions.is_empty()
            || questions.len() > 9
            || questions.iter().any(|q| {
                q.question.trim().is_empty()
                    || q.question.len() > 4096
                    || q.header.len() > 512
                    || q.options.len() > 8
                    || q.options.iter().any(|o| {
                        o.label.trim().is_empty()
                            || o.label.len() > 512
                            || o.description.len() > 2048
                    })
            })
        {
            return self.clear_questions();
        }
        for (index, q) in questions.iter_mut().enumerate() {
            q.id = format!("{call}:{index}");
            for option in &mut q.options {
                option.row = None;
            }
        }
        if self.question_call.as_deref() == Some(call) && self.questions == questions {
            return false;
        }
        self.question_call = Some(call.to_owned());
        self.questions = questions;
        true
    }

    fn event(&mut self, id: &str, record: &Value) -> bool {
        let payload = &record["payload"];
        if payload["thread_id"].as_str().is_some_and(|v| v != id) {
            return false;
        }
        let question_changed = self.question_event(record);
        // Once a tool or reasoning item enters this turn, its terminal output
        // must never be mistaken for a plain assistant reply.
        if self.turn_active && self.plain_turn {
            let non_chat_item = match record["type"].as_str() {
                Some("response_item") => !matches!(payload["type"].as_str(), Some("message")),
                Some("event_msg") => match payload["type"].as_str() {
                    Some("item_started" | "item_completed") => !matches!(
                        payload["item"]["type"].as_str(),
                        Some("UserMessage" | "AgentMessage")
                    ),
                    Some(t) => {
                        t.contains("reasoning") || t.starts_with("exec_") || t.contains("tool_call")
                    }
                    None => false,
                },
                _ => false,
            };
            if non_chat_item {
                self.plain_turn = false;
                return true;
            }
        }
        if record["type"] != "event_msg" {
            return question_changed;
        }
        match payload["type"].as_str() {
            Some("task_started" | "turn_started") => {
                self.current_user_confirmed = false;
                self.plain_turn = true;
                return !std::mem::replace(&mut self.turn_active, true) || question_changed;
            }
            Some("task_complete" | "turn_complete" | "turn_aborted") => {
                return std::mem::take(&mut self.turn_active) || question_changed;
            }
            _ => {}
        }
        if payload["type"] == "thread_rolled_back" {
            self.turn_active = false;
            let count = payload["num_turns"].as_u64().unwrap_or(0);
            for _ in 0..count {
                let Some(index) = self.messages.iter().rposition(|m| m.role == ChatRole::User)
                else {
                    self.messages.clear();
                    break;
                };
                self.messages.truncate(index);
            }
            self.last_format = None;
            return count != 0 || question_changed;
        }
        let Some((role, mut text, modern)) = visible_message(payload) else {
            return question_changed;
        };
        if text.trim().is_empty() {
            return false;
        }
        if text.len() > MAX_TEXT {
            let boundary = text.floor_char_boundary(MAX_TEXT - '…'.len_utf8());
            text.truncate(boundary);
            text.push('…');
        }
        if role == ChatRole::User {
            self.current_user_confirmed = true;
        }
        let msg = ChatMessage { role, text };
        // Some CLI versions emit both a completed item and its legacy event.
        if self.last_format.is_some_and(|format| format != modern)
            && self.messages.last() == Some(&msg)
        {
            self.last_format = None;
            return false;
        }
        self.last_format = Some(modern);
        self.messages.push(msg);
        let mut bytes = 0;
        let keep = self
            .messages
            .iter()
            .rev()
            .take(MAX_MESSAGES)
            .take_while(|m| {
                bytes += m.text.len();
                bytes <= MAX_TEXT
            })
            .count();
        self.messages.drain(..self.messages.len() - keep);
        true
    }
}

fn visible_message(payload: &Value) -> Option<(ChatRole, String, bool)> {
    let kind = payload["type"].as_str()?;
    if kind == "item_completed" {
        let item = &payload["item"];
        let role = match item["type"].as_str()? {
            "UserMessage" => ChatRole::User,
            "AgentMessage" => ChatRole::Assistant,
            _ => return None,
        };
        let text = item["content"]
            .as_array()?
            .iter()
            .filter_map(|part| match part["type"].as_str()? {
                "Text" | "text" => part["text"].as_str(),
                "image" | "local_image" | "localImage" => Some("[图片]"),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Some((role, text, true));
    }
    let role = match kind {
        "user_message" => ChatRole::User,
        "agent_message" => ChatRole::Assistant,
        _ => return None,
    };
    Some((role, payload["message"].as_str()?.to_owned(), false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const FIRST: &str = "019abc00-afed-7100-0000-000000000001";
    const OTHER: &str = "019abc00-afed-7100-0000-000000000002";

    #[test]
    fn codex_question_tracks_call_identity_until_answer_abort_or_reset() {
        let mut reader = Reader::default();
        let event = |kind: &str| json!({"type":"event_msg","payload":{"type":kind}});
        let questions = json!({"questions":[{"id":"theme","header":"主题","question":"选择主题？",
            "options":[{"label":"蓝色","description":"蓝色界面"}]}]});
        let call = json!({"type":"response_item","payload":{"type":"function_call","name":"request_user_input",
            "call_id":"call_123","arguments":questions.to_string()}});
        for ending in [
            event("turn_aborted"),
            event("task_complete"),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"call_123"}}),
            event("thread_rolled_back"),
        ] {
            reader.event(FIRST, &event("task_started"));
            assert!(reader.event(FIRST, &call));
            assert_eq!(reader.questions[0].id, "call_123:0");
            assert_eq!(reader.questions[0].options[0].label, "蓝色");
            let other = json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"different"}});
            assert!(!reader.event(FIRST, &other));
            assert!(reader.event(FIRST, &ending));
            assert!(reader.questions.is_empty());
        }
        reader.event(FIRST, &call);
        reader.reset();
        assert!(reader.questions.is_empty());
    }

    #[test]
    fn codex_live_turn_omits_tool_and_reasoning_text_and_stops_on_abort() {
        let mut reader = Reader::default();
        let event = |kind: &str| json!({"type":"event_msg","payload":{"type":kind}});
        assert!(reader.event(FIRST, &event("task_started")));
        assert!(reader.turn_active && reader.plain_turn);
        assert!(reader.event(FIRST, &json!({"type":"response_item","payload":{"type":"function_call_output","output":"private"}})));
        assert!(reader.turn_active && !reader.plain_turn && reader.messages.is_empty());
        assert!(reader.event(FIRST, &event("turn_aborted")));
        assert!(!reader.turn_active);
        assert!(reader.event(FIRST, &event("task_started")));
        assert!(reader.event(FIRST, &event("agent_reasoning")));
        assert!(!reader.plain_turn);
        assert!(reader.event(FIRST, &event("task_complete")));
        assert!(!reader.turn_active && reader.messages.is_empty());
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static INDEX: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "atum-rollout-{}-{}",
                std::process::id(),
                INDEX.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn write(&self, id: &str, source: Value) -> PathBuf {
            let path = self
                .0
                .join(format!("rollout-2026-11-30T00-00-00-{id}.jsonl"));
            let header =
                json!({"type":"session_meta","payload":{"source":source,"id":id,"cwd":"/same"}});
            std::fs::write(&path, format!("{header}\n")).unwrap();
            path
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn completed(thread: &str, kind: &str, message: &str) -> Value {
        let content = if kind == "UserMessage" {
            "text"
        } else {
            "Text"
        };
        json!({"type":"event_msg","payload":{"thread_id":thread,"type":"item_completed","item":{"type":kind,"content":[{"type":content,"text":message}]}}})
    }

    #[test]
    fn binds_only_one_owned_user_rollout_and_resets_on_change() {
        let f = Fixture::new();
        let root = f.write(FIRST, json!("cli"));
        let child = f.write(OTHER, json!({"subagent":{"other":"guardian"}}));
        let mut reader = Reader::default();
        let paths = vec![root.clone(), child.clone()];
        assert!(reader.select(paths.clone(), None));
        assert_eq!(reader.id(), Some(FIRST));
        assert!(!reader.select(paths, None));
        assert!(reader.select(vec![child.clone()], None));
        assert_eq!(reader.id(), None);
        let second = f.write(OTHER, json!("cli"));
        assert!(!reader.select(vec![root.clone(), second.clone()], None));
        assert_eq!(reader.id(), None);
        assert!(reader.select(vec![root, second], Some(OTHER)));
        assert_eq!(reader.id(), Some(OTHER));
    }

    #[test]
    fn reads_complete_visible_records_once_across_appends_and_rollbacks() {
        let fixture = Fixture::new();
        let path = fixture.write(FIRST, json!("cli"));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let mut reader = Reader::default();
        reader.select(vec![path], None);
        writeln!(
            file,
            "{}",
            json!({"type":"response_item","payload":{"role":"user","content":"system context"}})
        )
        .unwrap();
        writeln!(file, "{}", completed(OTHER, "UserMessage", "unrelated")).unwrap();
        writeln!(file, "{}", completed(FIRST, "Reasoning", "private")).unwrap();
        writeln!(file, "{}", completed(FIRST, "UserMessage", "你好")).unwrap();
        writeln!(
            file,
            "{}",
            json!({"type":"event_msg","payload":{"type":"user_message","message":"你好"}})
        )
        .unwrap();
        let reply = completed(FIRST, "AgentMessage", "一\n二").to_string();
        let mid = reply.find('二').unwrap() + 1;
        file.write_all(&reply.as_bytes()[..mid]).unwrap();
        assert_eq!(reader.read().unwrap(), (true, false));
        assert_eq!(
            reader.messages,
            vec![ChatMessage {
                role: ChatRole::User,
                text: "你好".into()
            }]
        );
        assert_eq!(reader.read().unwrap(), (false, false));
        file.write_all(&reply.as_bytes()[mid..]).unwrap();
        writeln!(file).unwrap();
        writeln!(file, "{}", completed(FIRST, "UserMessage", "second turn")).unwrap();
        writeln!(
            file,
            "{}",
            json!({"type":"event_msg","payload":{"type":"thread_rolled_back","num_turns":1}})
        )
        .unwrap();
        assert_eq!(reader.read().unwrap(), (true, false));
        assert_eq!(reader.messages.len(), 2);
        assert_eq!(
            reader.messages[1],
            ChatMessage {
                role: ChatRole::Assistant,
                text: "一\n二".into()
            }
        );
    }

    #[test]
    fn bounds_wire_text_on_utf8_boundaries_and_skips_large_tool_output() {
        let f = Fixture::new();
        let path = f.write(FIRST, json!("cli"));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(&vec![b'x'; MAX_LINE + 1]).unwrap();
        writeln!(file).unwrap();
        writeln!(
            file,
            "{}",
            completed(FIRST, "AgentMessage", &"汉".repeat(MAX_TEXT))
        )
        .unwrap();
        let mut reader = Reader::default();
        reader.select(vec![path], None);
        while reader.read().unwrap().1 {}
        assert_eq!(reader.messages.len(), 1);
        assert!(reader.messages[0].text.ends_with('…'));
        assert!(reader.messages[0].text.len() <= MAX_TEXT);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn discovers_rollout_via_open_file_of_the_exact_process() {
        let f = Fixture::new();
        let path = f.write(FIRST, json!("cli")).canonicalize().unwrap();
        let unopened = f.write(OTHER, json!("cli")).canonicalize().unwrap();
        let _open = File::open(&path).unwrap();
        let owned = crate::codex_transcript::files::open_files(std::process::id());
        assert!(owned.contains(&path));
        assert!(!owned.contains(&unopened));
    }
}
