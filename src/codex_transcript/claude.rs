//! Claude Code tracks its current session in a per-process registry. Transcripts
//! are opened only briefly for appends, so an open file or cwd cannot identify it.
use super::{
    images::{remove_marker, ImagePaths, MAX_IMAGES},
    rollout, ChatImage, ChatMessage, ChatOption, ChatProvider, ChatQuestion, ChatRole, Jsonl,
    Process, State, TurnPreview,
};
use crate::render_signal::RenderSignal;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, Weak,
};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

type Report = (Process, String, Option<PathBuf>);

pub(super) fn transcript_matches(path: &Path, id: &str) -> bool {
    path.is_absolute()
        && rollout::valid_uuid(id)
        && path.extension().is_some_and(|ext| ext == "jsonl")
        && path.file_stem().is_some_and(|stem| stem == id)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Registration {
    pid: u32,
    session_id: String,
    started_at: u64,
    cwd: PathBuf,
    kind: Option<String>,
    status: Option<String>,
}

fn start_millis(process: Process) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        Some(process.started / 1000)
    }
    #[cfg(windows)]
    {
        (process.started / 10_000).checked_sub(11_644_473_600_000)
    }
    #[cfg(target_os = "linux")]
    {
        static BOOT: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
        let boot = (*BOOT.get_or_init(|| {
            std::fs::read_to_string("/proc/stat")
                .ok()?
                .lines()
                .find_map(|l| l.strip_prefix("btime "))?
                .parse::<u64>()
                .ok()
        }))?;
        let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) })
            .ok()?
            .max(1);
        Some(boot * 1000 + process.started * 1000 / hz)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = process;
        None
    }
}

fn registration(path: &Path, process: Process) -> Option<Registration> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 128 * 1024 {
        return None;
    }
    let entry: Registration =
        serde_json::from_reader(std::fs::File::open(path).ok()?.take(128 * 1024)).ok()?;
    (entry.pid == process.pid
        && rollout::valid_uuid(&entry.session_id)
        && entry.kind.as_deref().is_none_or(|s| s == "interactive")
        && start_millis(process).is_none_or(|start| entry.started_at >= start))
    .then_some(entry)
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Source {
    registry: Option<PathBuf>,
    id: String,
    reported_id: Option<String>,
}

impl Source {
    pub(super) fn current(&self, process: Process, report: Option<&Report>) -> bool {
        let report = report.filter(|r| r.0 == process);
        if report.map(|r| &r.1) != self.reported_id.as_ref() {
            return false;
        }
        match &self.registry {
            Some(path) => registration(path, process).is_some_and(|r| r.session_id == self.id),
            None => report.is_some_and(|r| r.1 == self.id),
        }
    }
}

#[derive(Default)]
struct Reader {
    cwd: Option<PathBuf>,
    source: Option<Source>,
    path: Option<PathBuf>,
    next_scan: Option<Instant>,
    tail: Jsonl,
    conversation: Conversation,
    registered: bool,
    status: Option<String>,
    idle_since: Option<Instant>,
}

impl Reader {
    fn poll(
        &mut self,
        root: Option<&Path>,
        process: Process,
        report: Option<&Report>,
    ) -> (bool, bool) {
        let registry = root.map(|p| p.join("sessions").join(format!("{}.json", process.pid)));
        let entry = registry.as_deref().and_then(|p| registration(p, process));
        self.registered |= entry.is_some();
        let id = entry.as_ref().map(|e| e.session_id.as_str()).or_else(|| {
            // A missing or incomplete replacement pid file must not resurrect an old hook.
            (!self.registered)
                .then(|| report.map(|r| r.1.as_str()))
                .flatten()
        });
        let source = id.map(|id| Source {
            registry: registry.filter(|_| entry.is_some()),
            id: id.to_owned(),
            reported_id: report.map(|r| r.1.clone()),
        });
        let new_id = source.as_ref().map(|s| &s.id) != self.source.as_ref().map(|s| &s.id);
        let status = entry.as_ref().and_then(|e| e.status.clone());
        let mut changed = new_id || self.status != status;
        if new_id || self.status != status {
            self.idle_since = (status.as_deref() == Some("idle")
                && !new_id
                && self.status.as_deref() == Some("busy"))
            .then(Instant::now);
        }
        self.status = status;
        self.source = source;
        if new_id {
            self.path = None;
            self.next_scan = None;
            self.tail = Jsonl::default();
            self.conversation = Conversation::default();
        }
        let Some(id) = id else {
            return (changed, false);
        };
        let reported_path = report.filter(|r| r.1 == id).and_then(|r| r.2.as_ref());
        let mut path = reported_path.cloned().or_else(|| self.path.clone());
        if path.is_none() && self.next_scan.is_none_or(|at| at <= Instant::now()) {
            self.next_scan = Some(Instant::now() + Duration::from_millis(800));
            if let Some(root) = root {
                path = locate(root, id, entry.as_ref().map(|e| e.cwd.as_path()));
            }
        }
        if self.path != path {
            self.path = path;
            self.tail = Jsonl::default();
            self.conversation = Conversation::default();
            changed = true;
        }
        let Some(path) = self.path.as_ref() else {
            return (changed, false);
        };
        let conversation = &mut self.conversation;
        let (read, pending) = self
            .tail
            .read(path, |record| match record {
                Some(record) => conversation.event_at(id, record, self.cwd.as_deref()),
                None => {
                    *conversation = Conversation::default();
                    true
                }
            })
            .unwrap_or_default();
        (changed || read, pending)
    }
}

// Project names are sanitized and long paths can be hashed. For a resumed
// session lookup an exact UUID, including when the launch directory differs.
pub(super) fn locate(root: &Path, id: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let projects = root.join("projects");
    let file = format!("{id}.jsonl");
    if let Some(cwd) = cwd.and_then(Path::to_str) {
        let key: String = cwd
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let path = projects.join(key).join(&file);
        if path.is_file() {
            return Some(path);
        }
    }
    let mut matches = std::fs::read_dir(projects)
        .ok()?
        .flatten()
        .map(|dir| dir.path().join(&file))
        .filter(|path| path.is_file());
    let only = matches.next()?;
    matches.next().is_none().then_some(only)
}

#[derive(Default)]
pub(super) struct Conversation {
    pub(super) archive: Option<super::history::Capture>,
    pub(super) messages: Vec<ChatMessage>,
    questions: Vec<ChatQuestion>,
    question_call: Option<String>,
    active: bool,
    plain: bool,
    message_count: usize,
    last_reply: Option<crate::api::schema::AgentCompletedReply>,
    // Claude writes content blocks separately, with the same model message ID.
    candidate: Option<crate::api::schema::AgentCompletedReply>,
    // A rewind can append a second branch in the same transcript.
    ancestry: VecDeque<(String, usize)>,
    ancestry_ids: HashSet<String>,
}

impl Conversation {
    fn preview(&self, status: Option<&str>) -> TurnPreview {
        if !self.active || matches!(status, Some("idle")) {
            TurnPreview::Inactive
        } else if self.plain {
            TurnPreview::PlainReply
        } else {
            TurnPreview::StatusOnly
        }
    }

    #[cfg(test)]
    fn event(&mut self, id: &str, record: &Value) -> bool {
        self.event_at(id, record, None)
    }

    pub(super) fn event_at(&mut self, id: &str, record: &Value, cwd: Option<&Path>) -> bool {
        let paths = ImagePaths {
            cwd,
            codex_thread: None,
        };
        if record["sessionId"] != id
            || record["isSidechain"] == true
            || record["agentId"].is_string()
        {
            return false;
        }
        let Some(uuid) = record["uuid"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128)
        else {
            return false;
        };
        if self.ancestry_ids.contains(uuid) {
            return false;
        }
        let mut changed = false;
        if let Some(parent) = record["parentUuid"].as_str() {
            if self.ancestry.back().is_some_and(|(last, _)| last != parent) {
                if let Some(index) = self.ancestry.iter().rposition(|(uuid, _)| uuid == parent) {
                    let upto = self.ancestry[index].1;
                    let removed = self.message_count.saturating_sub(upto);
                    self.messages
                        .truncate(self.messages.len().saturating_sub(removed));
                    self.candidate = None;
                    if self.last_reply.as_ref().is_some_and(|reply| {
                        self.ancestry
                            .iter()
                            .skip(index + 1)
                            .any(|(id, _)| id == &reply.id)
                    }) {
                        self.last_reply = None;
                    }
                    self.message_count = upto;
                    for (id, _) in self.ancestry.drain(index + 1..) {
                        self.ancestry_ids.remove(&id);
                    }
                    self.questions.clear();
                    self.question_call = None;
                    changed = true;
                }
            }
        }
        let kind = record["type"].as_str();
        let message = &record["message"];
        let visible = record["isMeta"] != true
            && record["isCompactSummary"] != true
            && record["isVisibleInTranscriptOnly"] != true;
        match kind {
            Some("user") if message["role"] == "user" => {
                let blocks = message["content"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let result = blocks.iter().any(|b| b["type"] == "tool_result");
                if result {
                    if visible {
                        let images: Vec<_> = blocks
                            .iter()
                            .filter(|block| {
                                block["type"] == "tool_result" && block["is_error"] != true
                            })
                            .flat_map(|block| block["content"].as_array().into_iter().flatten())
                            .filter_map(|block| paths.block(block))
                            .take(MAX_IMAGES)
                            .collect();
                        if !images.is_empty() {
                            self.push(ChatRole::Assistant, String::new(), images);
                            changed = true;
                        }
                    }
                    if self.question_call.as_ref().is_some_and(|call| {
                        blocks.iter().any(|b| b["tool_use_id"] == call.as_str())
                    }) {
                        let answers = &record["toolUseResult"]["answers"];
                        let answer = self
                            .questions
                            .iter()
                            .filter_map(|q| {
                                let answer = answers.get(&q.question)?.as_str()?.trim();
                                (!answer.is_empty()).then(|| format!("{}\n{answer}", q.question))
                            })
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        if !answer.is_empty() {
                            self.push(ChatRole::User, answer, Vec::new());
                        }
                        self.questions.clear();
                        self.question_call = None;
                        changed = true;
                    }
                } else if visible
                    && record["origin"]["kind"]
                        .as_str()
                        .is_none_or(|kind| kind == "human")
                {
                    let images = paths.blocks(&message["content"]);
                    let user = user_text(record).or_else(|| {
                        (!images.is_empty() && visible_text(&message["content"]).is_none())
                            .then(|| (String::new(), false))
                    });
                    if let Some((mut text, local_command)) = user {
                        self.candidate = None;
                        for id in record["imagePasteIds"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .take(images.len())
                            .filter_map(Value::as_u64)
                        {
                            let marker = format!("[Image #{id}]");
                            if let Some(start) = text.find(&marker) {
                                remove_marker(&mut text, start, start + marker.len());
                            }
                        }
                        self.push(ChatRole::User, text, images);
                        self.questions.clear();
                        self.question_call = None;
                        self.active = !local_command;
                        self.plain = !local_command;
                        changed = true;
                    }
                }
            }
            Some("assistant") if visible && message["role"] == "assistant" => {
                if let Some(blocks) = message["content"].as_array() {
                    for block in blocks {
                        if block["type"] != "text" {
                            self.plain = false;
                            changed = true;
                        }
                        if block["type"] == "tool_use" && block["name"] == "AskUserQuestion" {
                            self.questions = questions(block);
                            self.question_call = block["id"].as_str().map(str::to_owned);
                            changed = true;
                        }
                    }
                }
                let mut text = visible_text(&message["content"]).unwrap_or_default();
                let message_id = message["id"].as_str().unwrap_or(uuid);
                if self
                    .candidate
                    .as_ref()
                    .is_some_and(|reply| reply.id != message_id)
                {
                    self.candidate = None;
                }
                let uses_tool = message["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_use"));
                if uses_tool
                    || matches!(
                        message["stop_reason"].as_str(),
                        Some("tool_use" | "max_tokens")
                    )
                {
                    self.candidate = None;
                } else if !text.is_empty() {
                    let candidate = self.candidate.get_or_insert_with(|| {
                        crate::api::schema::AgentCompletedReply {
                            id: message_id.to_owned(),
                            text: String::new(),
                        }
                    });
                    if !candidate.text.is_empty() {
                        candidate.text.push_str("\n\n");
                    }
                    candidate.text.push_str(&text);
                }
                if matches!(
                    message["stop_reason"].as_str(),
                    Some("end_turn" | "stop_sequence")
                ) {
                    self.complete_reply(uuid);
                }
                let mut images = paths.blocks(&message["content"]);
                paths.markdown(&mut text, &mut images);
                if !text.trim().is_empty() || !images.is_empty() {
                    self.push(ChatRole::Assistant, text, images);
                    changed = true;
                }
                if matches!(
                    message["stop_reason"].as_str(),
                    Some("end_turn" | "stop_sequence" | "max_tokens")
                ) {
                    self.active = false;
                    changed = true;
                }
            }
            Some("system") if record["subtype"] == "turn_duration" => {
                self.complete_reply(uuid);
                self.active = false;
                changed = true;
            }
            _ => {}
        }
        self.ancestry_ids.insert(uuid.to_owned());
        self.ancestry
            .push_back((uuid.to_owned(), self.message_count));
        if self.archive.is_none() && self.ancestry.len() > 512 {
            if let Some((id, _)) = self.ancestry.pop_front() {
                self.ancestry_ids.remove(&id);
            }
        }
        changed
    }

    fn complete_reply(&mut self, uuid: &str) {
        if let Some(mut reply) = self.candidate.take() {
            reply.id = uuid.to_owned();
            self.last_reply = Some(reply);
        }
    }

    fn push(&mut self, role: ChatRole, mut text: String, images: Vec<ChatImage>) {
        if self.archive.is_none() {
            rollout::limit_text(&mut text);
        }
        rollout::push_message(
            &mut self.messages,
            ChatMessage { role, text, images },
            self.archive.as_mut(),
        );
        self.message_count += 1;
    }
}

fn visible_text(content: &Value) -> Option<String> {
    let text = match content.as_str() {
        Some(text) => text.to_owned(),
        None => content
            .as_array()?
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n\n"),
    };
    (!text.trim().is_empty()).then_some(text)
}

fn user_text(record: &Value) -> Option<(String, bool)> {
    let text = visible_text(&record["message"]["content"])?;
    // Typed user text can legitimately contain the same XML.
    if record["origin"]["kind"] == "human" || record["promptSource"] == "typed" {
        return Some((text, false));
    }
    let command = text.trim();
    if let Some(wrapped) = command.strip_prefix("<command-name>") {
        let (name, rest) = wrapped.split_once("</command-name>")?;
        let args = rest
            .split_once("<command-args>")?
            .1
            .strip_suffix("</command-args>")?
            .trim();
        let name = name.trim();
        if !name.starts_with('/') || name.chars().any(char::is_whitespace) {
            return None;
        }
        let command = if args.is_empty() {
            name.to_owned()
        } else {
            format!("{name} {args}")
        };
        return Some((command, true));
    }
    if [
        "<local-command-caveat>",
        "<local-command-stdout>",
        "<local-command-stderr>",
    ]
    .iter()
    .any(|tag| command.starts_with(tag))
    {
        return None;
    }
    Some((text, false))
}

fn questions(block: &Value) -> Vec<ChatQuestion> {
    let Some(call) = block["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 256)
    else {
        return Vec::new();
    };
    let Some(list) = block["input"]["questions"]
        .as_array()
        .filter(|v| (1..=4).contains(&v.len()))
    else {
        return Vec::new();
    };
    list.iter()
        .enumerate()
        .map(|(i, value)| {
            let field = |key: &str, max| {
                value[key]
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && s.len() <= max)
                    .map(str::to_owned)
            };
            let options = value["options"]
                .as_array()?
                .iter()
                .map(|o| {
                    Some(ChatOption {
                        label: o["label"]
                            .as_str()
                            .filter(|s| !s.trim().is_empty() && s.len() <= 512)?
                            .into(),
                        description: o["description"].as_str().unwrap_or("").to_owned(),
                        row: None,
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            if !(2..=8).contains(&options.len())
                || options.iter().any(|o| o.description.len() > 2048)
            {
                return None;
            }
            Some(ChatQuestion {
                id: format!("{call}:{i}"),
                header: field("header", 512)?,
                question: field("question", 4096)?,
                options,
                multi_select: value["multiSelect"] == true,
                checked: Vec::new(),
                custom_option: None,
                advance_option: None,
            })
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

pub(super) async fn follow(
    process: Process,
    owner: Weak<Mutex<State>>,
    dirty: Arc<RenderSignal>,
    wake: Arc<Notify>,
    content_seq: Arc<AtomicU64>,
) {
    let root = tokio::task::spawn_blocking(move || {
        crate::platform::process_claude_config(process.pid)
            .filter(|p| p.is_absolute())
            .or_else(|| crate::integration::claude_dir().ok())
    })
    .await
    .ok()
    .flatten();
    let mut reader = Reader {
        cwd: crate::platform::process_cwd(process.pid),
        ..Reader::default()
    };
    let mut indexed = super::history::Registration::default();
    let mut revision = 0;
    loop {
        let Some(shared) = owner.upgrade() else {
            return;
        };
        let report = shared
            .lock()
            .unwrap()
            .reported
            .as_ref()
            .filter(|r| r.0 == process)
            .cloned();
        drop(shared);
        let directory = root.clone();
        let Ok((next, changed, pending)) = tokio::task::spawn_blocking(move || {
            let (changed, pending) = reader.poll(directory.as_deref(), process, report.as_ref());
            (reader, changed, pending)
        })
        .await
        else {
            return;
        };
        reader = next;
        let source = {
            let Some(shared) = owner.upgrade() else {
                return;
            };
            let mut state = shared.lock().unwrap();
            if !state
                .live
                .as_ref()
                .is_some_and(|l| l.process == process && l.chat.provider == ChatProvider::Claude)
            {
                return;
            }
            let id = reader.source.as_ref().map(|s| s.id.as_str());
            let binding = ChatProvider::Claude.binding(state.binding.bind(process, id));
            let live = state.live.as_mut().unwrap();
            live.ready = id.is_some();
            live.update_reply(id, reader.conversation.last_reply.as_ref(), pending);
            live.claude_source.clone_from(&reader.source);
            let rebound = live.chat.binding != binding;
            live.chat.binding = binding;
            let conversation = &reader.conversation;
            let mut preview = conversation.preview(reader.status.as_deref());
            // Claude can publish idle before its final transcript record reaches disk.
            if conversation.active
                && reader
                    .idle_since
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
            {
                preview = TurnPreview::StatusOnly;
            }
            let turn_changed = live.update_turn(preview, rebound, &conversation.messages);
            if changed {
                live.chat.messages.clone_from(&conversation.messages);
                if live.questions != conversation.questions {
                    live.questions.clone_from(&conversation.questions);
                    live.question_page.current = None;
                    live.question_page.claude_input_ready_at = None;
                }
            }
            live.question_cursor = if !live.questions.is_empty() && reader.tail.complete() {
                reader.path.clone().map(|p| (p, reader.tail.offset))
            } else {
                None
            };
            let current = content_seq.load(Ordering::Acquire);
            let screen_changed = revision != current;
            revision = current;
            let registration = indexed.source(&live.chat.binding, id.zip(reader.path.as_deref()));
            let keyboard_ready = live.question_page.claude_keyboard_ready(Instant::now());
            if changed || screen_changed || turn_changed || keyboard_ready {
                state.revision += 1;
                dirty.request_generic();
                wake.notify_one();
            }
            registration
        };
        indexed
            .save(ChatProvider::Claude, source, reader.cwd.as_deref())
            .await;
        tokio::time::sleep(Duration::from_millis(if pending { 25 } else { 200 })).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    const FIRST: &str = "12345678-1234-1234-1234-123456789abc";
    const SECOND: &str = "87654321-1234-1234-1234-123456789abc";

    fn event(id: &str, uuid: &str, role: &str, content: Value) -> Value {
        json!({"type":role,"sessionId":id,"uuid":uuid,"isSidechain":false,"message":{"role":role,"content":content}})
    }

    #[test]
    fn completed_reply_excludes_tools_and_combines_public_blocks_of_final_message() {
        let mut conversation = Conversation::default();
        let mut record = event(
            FIRST,
            "tools",
            "assistant",
            json!([
                {"type":"text","text":"Progress"}, {"type":"tool_use","name":"inspect"}
            ]),
        );
        conversation.event(FIRST, &record);
        assert!(conversation.last_reply.is_none());
        record = event(
            FIRST,
            "part-one",
            "assistant",
            json!([
                {"type":"thinking","thinking":"private"}, {"type":"text","text":"part one"}
            ]),
        );
        record["message"]["id"] = json!("reply");
        conversation.event(FIRST, &record);
        assert!(conversation.last_reply.is_none());
        record["uuid"] = json!("part-two");
        record["message"]["content"] = json!([{"type":"text","text":"part two"}]);
        record["message"]["stop_reason"] = json!("end_turn");
        conversation.event(FIRST, &record);
        let reply = conversation.last_reply.unwrap();
        assert_eq!(reply.id, "part-two");
        assert_eq!(reply.text, "part one\n\npart two");
    }

    #[test]
    fn retains_image_only_turns_and_tool_result_images_while_hiding_private_blocks() {
        let mut conversation = Conversation::default();
        let block = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":super::super::images::SAMPLE_PNG}});
        conversation.event(FIRST, &event(FIRST, "u", "user", json!([block])));
        conversation.event(
            FIRST,
            &event(
                FIRST,
                "a",
                "assistant",
                json!([
            {"type":"text","text":"示意图"}, block, {"type":"thinking","thinking":"private"}]),
            ),
        );
        let result = event(
            FIRST,
            "tool",
            "user",
            json!([{"type":"tool_result","tool_use_id":"t","content":[
            {"type":"text","text":"private data"}, block]}]),
        );
        conversation.event(FIRST, &result);
        let mut meta = result;
        meta["uuid"] = json!("hidden");
        meta["isMeta"] = json!(true);
        conversation.event(FIRST, &meta);
        assert_eq!(conversation.messages.len(), 3);
        assert_eq!(conversation.messages[0].role, ChatRole::User);
        assert_eq!(conversation.messages[0].text, "");
        assert_eq!(conversation.messages[1].text, "示意图");
        assert_eq!(conversation.messages[2].role, ChatRole::Assistant);
        assert_eq!(conversation.messages[2].text, "");
        for message in &conversation.messages {
            assert_eq!(message.images.len(), 1);
            assert!(message.images[0].decode_preview().is_some());
        }
    }

    #[test]
    fn native_image_paste_ids_remove_only_the_corresponding_markers() {
        let mut conversation = Conversation::default();
        let image = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":super::super::images::SAMPLE_PNG}});
        let mut user = event(
            FIRST,
            "u",
            "user",
            json!([
            {"type":"text","text":"[Image #3] [Image #5]check-images [Image #3]"},image,image]),
        );
        user["origin"] = json!({"kind":"human"});
        user["imagePasteIds"] = json!([3, 5]);
        assert!(conversation.event(FIRST, &user));
        assert_eq!(conversation.messages[0].text, "check-images [Image #3]");
        assert_eq!(conversation.messages[0].images.len(), 2);
        let mut metadata = event(
            FIRST,
            "m",
            "user",
            json!([
            {"type":"text","text":"[Image: source: /private/secret.png]"}]),
        );
        metadata["isMeta"] = json!(true);
        conversation.event(FIRST, &metadata);
        assert_eq!(conversation.messages.len(), 1);
    }

    #[test]
    fn pid_registry_separates_same_directory_sessions_and_invalidates_old_binding() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sessions = root.join("sessions");
        let project = root.join("projects").join("-test");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        for (id, text) in [(FIRST, "first pane"), (SECOND, "second pane")] {
            let path = project.join(format!("{id}.jsonl"));
            let mut file = std::fs::File::create(path).unwrap();
            writeln!(file, "{}", event(id, "1", "user", json!(text))).unwrap();
            // A partial record and an unrelated session id cannot leak into the projection.
            writeln!(
                file,
                "{}",
                event(
                    if id == FIRST { SECOND } else { FIRST },
                    "wrong",
                    "user",
                    json!("other pane")
                )
            )
            .unwrap();
            write!(
                file,
                "{}",
                event(
                    id,
                    "2",
                    "assistant",
                    json!([{"type":"text","text":"reply"}])
                )
            )
            .unwrap();
        }
        let pid = Process::new(std::process::id()).unwrap();
        let registry = sessions.join(format!("{}.json", pid.pid));
        let set = |id| {
            std::fs::write(&registry, json!({"pid":pid.pid, "startedAt":u64::MAX,"sessionId":id,"kind":"interactive","cwd":"/test","status":"busy"}).to_string()).unwrap();
        };
        set(FIRST);
        let mut reader = Reader::default();
        reader.poll(Some(root), pid, None);
        assert_eq!(reader.conversation.messages.len(), 1);
        assert_eq!(reader.conversation.messages[0].text, "first pane");
        let first = reader.source.clone().unwrap();
        assert!(first.current(pid, None));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(reader.path.as_ref().unwrap())
            .unwrap();
        writeln!(file).unwrap();
        reader.poll(Some(root), pid, None);
        assert_eq!(reader.conversation.messages[1].text, "reply");

        set(SECOND);
        assert!(!first.current(pid, None));
        reader.poll(Some(root), pid, None);
        assert_eq!(reader.conversation.messages.len(), 1);
        assert_eq!(reader.conversation.messages[0].text, "second pane");
        // Temporary replacement of the pid file cannot select an old SessionStart.
        std::fs::write(&registry, "{").unwrap();
        reader.poll(Some(root), pid, Some(&(pid, FIRST.into(), None)));
        assert!(reader.source.is_none());
        assert!(reader.conversation.messages.is_empty());
    }

    #[test]
    fn slash_commands_show_the_native_command_and_hide_runtime_output() {
        let wrapped = "<command-name>/clear</command-name>\n   <command-message>clear</command-message>\n  <command-args></command-args>";
        let mut entry = event(FIRST, "command", "user", json!(wrapped));
        assert_eq!(user_text(&entry), Some(("/clear".into(), true)));
        entry["origin"] = json!({"kind":"human"});
        assert_eq!(user_text(&entry), Some((wrapped.into(), false)));
        let output = event(
            FIRST,
            "output",
            "user",
            json!("<local-command-stdout>Cleared</local-command-stdout>"),
        );
        assert_eq!(user_text(&output), None);
    }

    #[test]
    fn pending_questions_filter_private_blocks_and_follow_rewinds() {
        let mut conversation = Conversation::default();
        let mut apply = |value| conversation.event(FIRST, &value);
        apply(event(FIRST, "user", "user", json!("question")));
        let mut tool = event(
            FIRST,
            "tool",
            "assistant",
            json!([
            {"type":"thinking","thinking":"secret"},
            {"type":"text","text":"Visible"},
            {"type":"tool_use","id":"ask","name":"AskUserQuestion","input":{"questions":[
                {"question":"Select targets","header":"Platform","multiSelect":true,"options":[
                    {"label":"macOS","description":"Desktop"},{"label":"iOS","description":"Phone"}]}
            ]}}]),
        );
        tool["parentUuid"] = json!("user");
        apply(tool);
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(conversation.messages[1].text, "Visible");
        assert_eq!(conversation.questions[0].id, "ask:0");
        assert!(conversation.questions[0].multi_select);
        assert_eq!(conversation.questions[0].options.len(), 2);

        let mut result = event(
            FIRST,
            "result",
            "user",
            json!([{"type":"tool_result","tool_use_id":"ask","content":"internal"},{"type":"text","text":"internal too"}]),
        );
        result["toolUseResult"] = json!({"answers":{"Select targets":"macOS, iOS"}});
        conversation.event(FIRST, &result);
        assert!(conversation.questions.is_empty());
        assert_eq!(
            conversation.messages.last().unwrap().text,
            "Select targets\nmacOS, iOS"
        );
        let mut branch = event(
            FIRST,
            "replacement",
            "assistant",
            json!([{"type":"text","text":"replacement"}]),
        );
        branch["parentUuid"] = json!("user");
        conversation.event(FIRST, &branch);
        conversation.event(FIRST, &branch);
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(conversation.messages[1].text, "replacement");
        let mut compact = event(FIRST, "summary", "user", json!("private summary"));
        compact["isCompactSummary"] = json!(true);
        conversation.event(FIRST, &compact);
        let mut side = event(
            FIRST,
            "side",
            "assistant",
            json!([{"type":"text","text":"subagent output"}]),
        );
        side["isSidechain"] = json!(true);
        conversation.event(FIRST, &side);
        assert_eq!(conversation.messages.len(), 2);
    }
}
