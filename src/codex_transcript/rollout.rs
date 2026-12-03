use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::images::{remove_marker, ImagePaths};
use super::{ChatMessage, ChatQuestion, ChatRole};

// One 16 MiB image expands to about 22 MiB in a JSONL record.
pub(super) const MAX_LINE: usize = 32 * 1024 * 1024;
const MAX_HEADER: usize = 4 * 1024 * 1024;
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

pub(crate) fn valid_uuid(id: &str) -> bool {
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
pub(super) fn user_rollout(path: &Path) -> Option<bool> {
    let expected = rollout_id(path)?;
    if !path.metadata().ok()?.is_file() {
        return Some(false);
    }
    let file = File::open(path).ok()?;
    let mut line = Vec::new();
    BufReader::new(file.take(MAX_HEADER as u64))
        .read_until(b'\n', &mut line)
        .ok()?;
    if !line.ends_with(b"\n") {
        return (line.len() == MAX_HEADER).then_some(false);
    }
    let Ok(record) = serde_json::from_slice::<Value>(&line) else {
        return Some(false);
    };
    Some(user_header(&record, expected))
}

pub(super) fn user_header(record: &Value, expected: &str) -> bool {
    let meta = &record["payload"];
    record["type"] == "session_meta"
        && meta["id"] == expected
        && meta["source"].is_string()
        && meta["thread_source"]
            .as_str()
            .is_none_or(|source| source == "user")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Completed,
    Legacy,
    ResponseImages,
    Tool,
    Generated,
}

#[derive(Default)]
pub(super) struct Reader {
    pub(super) settings: super::settings::Settings,
    pub(super) cwd: Option<PathBuf>,
    pub(super) candidates: Vec<PathBuf>,
    hint: Option<String>,
    headers_complete: bool,
    pub(super) selected: Option<(PathBuf, String)>,
    pub(super) archive: Option<super::history::Capture>,
    tail: super::Jsonl,
    last_format: Option<Format>,
    seen_formats: u8,
    last_image_call: Option<String>,
    turn_active: bool,
    current_user_confirmed: bool,
    plain_turn: bool,
    pub(super) last_reply: Option<crate::api::schema::AgentCompletedReply>,
    final_text: Option<String>,
    record_number: u64,
    pub(super) messages: Vec<ChatMessage>,
    pub(super) questions: Vec<ChatQuestion>,
    question_call: Option<String>,
}

impl Reader {
    pub(super) fn new(cwd: Option<PathBuf>) -> Self {
        Self {
            cwd,
            ..Self::default()
        }
    }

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
        self.settings = Default::default();
        self.tail = super::Jsonl::default();
        self.last_format = None;
        self.last_image_call = None;
        self.last_reply = None;
        self.final_text = None;
        self.record_number = 0;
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

    pub(super) fn selected_source(&self) -> Option<(&str, &Path)> {
        self.selected
            .as_ref()
            .map(|(path, id)| (id.as_str(), path.as_path()))
    }

    pub(super) fn id(&self) -> Option<&str> {
        self.selected.as_ref().map(|(_, id)| id.as_str())
    }

    pub(super) fn question_cursor(&self) -> Option<(PathBuf, u64)> {
        if self.questions.is_empty() || !self.tail.complete() {
            return None;
        }
        Some((self.selected.as_ref()?.0.clone(), self.tail.offset))
    }

    /// Keep a byte cursor and retain unfinished records across reads. Large tool
    /// payloads are discarded without allocating their full unbounded line.
    pub(super) fn read(&mut self) -> std::io::Result<(bool, bool)> {
        let Some((path, id)) = self.selected.clone() else {
            return Ok((false, false));
        };
        let mut tail = std::mem::take(&mut self.tail);
        let result = tail.read(&path, |record| match record {
            Some(record) => self.event(&id, record),
            None => {
                self.reset();
                true
            }
        });
        self.tail = tail;
        result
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

    pub(super) fn event(&mut self, id: &str, record: &Value) -> bool {
        let payload = &record["payload"];
        if payload["thread_id"].as_str().is_some_and(|v| v != id) {
            return false;
        }
        self.record_number += 1;
        if record["type"] == "turn_context" {
            let settings = super::settings::Settings::turn(payload);
            let changed = self.settings != settings;
            self.settings = settings;
            return changed;
        }
        let mut changed = self.question_event(record);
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
                changed = true;
            }
        }
        if record["type"] == "event_msg" {
            match payload["type"].as_str() {
                Some("task_started" | "turn_started") => {
                    self.final_text = None;
                    self.current_user_confirmed = false;
                    self.last_format = None;
                    self.last_image_call = None;
                    self.plain_turn = true;
                    return !std::mem::replace(&mut self.turn_active, true) || changed;
                }
                Some("task_complete" | "turn_complete") => {
                    let text = payload["last_agent_message"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| self.final_text.take());
                    self.final_text = None;
                    if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
                        let key = payload["turn_id"]
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("record-{}", self.record_number));
                        self.last_reply =
                            Some(crate::api::schema::AgentCompletedReply { id: key, text });
                        changed = true;
                    }
                    return std::mem::take(&mut self.turn_active) || changed;
                }
                Some("turn_aborted") => {
                    self.final_text = None;
                    return std::mem::take(&mut self.turn_active) || changed;
                }
                _ => {}
            }
            if payload["type"] == "thread_rolled_back" {
                self.turn_active = false;
                let count = payload["num_turns"].as_u64().unwrap_or(0);
                if count > 0 {
                    self.final_text = None;
                    self.last_reply = None;
                }
                for _ in 0..count {
                    let Some(index) = self.messages.iter().rposition(|m| m.role == ChatRole::User)
                    else {
                        self.messages.clear();
                        break;
                    };
                    self.messages.truncate(index);
                }
                self.last_format = None;
                return count != 0 || changed;
            }
        }
        let paths = ImagePaths {
            cwd: self.cwd.as_deref(),
            // Use the bound rollout's storage root. A pane can override CODEX_HOME
            // without changing the long-lived Atum server environment.
            codex_thread: self.selected.as_ref().and_then(|(path, id)| {
                let directory = path.ancestors().skip(1).take(4).find(|p| {
                    p.file_name()
                        .is_some_and(|name| name == "sessions" || name == "archived_sessions")
                })?;
                Some((directory.parent()?, id.as_str()))
            }),
        };
        let Some((mut msg, format, call)) = visible_message(record, &paths) else {
            return changed;
        };
        if msg.role == ChatRole::Assistant {
            if !msg.text.is_empty()
                && (payload["phase"] == "final_answer"
                    || payload["item"]["phase"] == "final_answer")
            {
                self.final_text = Some(msg.text.clone());
            }
            paths.markdown(&mut msg.text, &mut msg.images);
        }
        if msg.text.trim().is_empty() && msg.images.is_empty() {
            return changed;
        }
        if self.archive.is_none() {
            limit_text(&mut msg.text);
        }
        if msg.role == ChatRole::User {
            self.current_user_confirmed = true;
        }
        // A single message can appear as an event, a completed item and a
        // model-facing response item. The latter may contain the only usable image.
        if let (Some(previous), Some(last)) = (self.last_format, self.messages.last_mut()) {
            let user_or_reply = matches!(
                format,
                Format::Completed | Format::Legacy | Format::ResponseImages
            ) && matches!(
                previous,
                Format::Completed | Format::Legacy | Format::ResponseImages
            ) && self.seen_formats & (1 << format as u8) == 0
                && (msg.text == last.text || msg.text.is_empty() || last.text.is_empty());
            let same_output = call.is_some()
                && call == self.last_image_call.as_deref()
                && matches!(format, Format::Generated | Format::Tool)
                && matches!(previous, Format::Generated | Format::Tool);
            if last.role == msg.role && (user_or_reply || same_output) {
                let mut updated = false;
                if last.text.is_empty() && !msg.text.is_empty() {
                    last.text = msg.text;
                    updated = true;
                }
                for (index, image) in msg.images.into_iter().enumerate() {
                    if let Some(old) = last.images.get_mut(index) {
                        if old.png_base64.is_empty() && !image.png_base64.is_empty() {
                            *old = image;
                            updated = true;
                        }
                    } else {
                        last.images.push(image);
                        updated = true;
                    }
                }
                self.last_format = Some(format);
                self.seen_formats |= 1 << format as u8;
                if updated && self.archive.is_none() {
                    trim_history(&mut self.messages);
                }
                return changed || updated;
            }
        }
        self.last_format = Some(format);
        self.seen_formats = 1 << format as u8;
        self.last_image_call = call.filter(|s| s.len() <= 256).map(str::to_owned);
        push_message(&mut self.messages, msg, self.archive.as_mut());
        true
    }
}

pub(super) fn limit_text(text: &mut String) {
    if text.len() > MAX_TEXT {
        let boundary = text.floor_char_boundary(MAX_TEXT - '…'.len_utf8());
        text.truncate(boundary);
        text.push('…');
    }
}

pub(super) fn push_message(
    messages: &mut Vec<ChatMessage>,
    msg: ChatMessage,
    archive: Option<&mut super::history::Capture>,
) {
    if let Some(archive) = archive {
        archive.push(messages, msg);
        return;
    }
    messages.push(msg);
    trim_history(messages);
}

fn trim_history(messages: &mut Vec<ChatMessage>) {
    let mut bytes = 0;
    let keep = messages
        .iter()
        .rev()
        .take(MAX_MESSAGES)
        .take_while(|m| {
            bytes += m.text.len();
            bytes <= MAX_TEXT
        })
        .count();
    messages.drain(..messages.len() - keep);
    fit_previews(messages, 1024 * 1024);
}

pub(crate) fn fit_previews(messages: &mut [ChatMessage], mut remaining: usize) {
    for message in messages.iter_mut().rev() {
        for image in &mut message.images {
            if image.png_base64.len() > remaining {
                image.png_base64 = String::new();
            } else {
                remaining -= image.png_base64.len();
            }
        }
    }
}

fn remove_codex_markers(text: &mut String, part: &Value) {
    let elements = part["text_elements"]
        .as_array()
        .or_else(|| part["textElements"].as_array());
    let Some(elements) = elements else { return };
    for element in elements.iter().rev() {
        let range = element.get("byte_range").unwrap_or(&element["byteRange"]);
        let bounds = range["start"].as_u64().zip(range["end"].as_u64());
        let Some((start, end)) =
            bounds.and_then(|(s, e)| Some((usize::try_from(s).ok()?, usize::try_from(e).ok()?)))
        else {
            continue;
        };
        let Some(marker) = element["placeholder"].as_str() else {
            continue;
        };
        let Some(number) = marker
            .strip_prefix("[Image #")
            .and_then(|s| s.strip_suffix(']'))
        else {
            continue;
        };
        if number.parse::<u32>().is_ok() && text.get(start..end) == Some(marker) {
            remove_marker(text, start, end);
        }
    }
}

fn visible_message<'a>(
    record: &'a Value,
    paths: &ImagePaths<'_>,
) -> Option<(ChatMessage, Format, Option<&'a str>)> {
    let payload = &record["payload"];
    let kind = payload["type"].as_str()?;
    let item = &payload["item"];
    let (role, text, images, format) = match (record["type"].as_str()?, kind) {
        ("event_msg", "item_completed")
            if matches!(
                item["type"].as_str(),
                Some("UserMessage" | "AgentMessage" | "userMessage" | "agentMessage")
            ) =>
        {
            let role = if matches!(item["type"].as_str(), Some("UserMessage" | "userMessage")) {
                ChatRole::User
            } else {
                ChatRole::Assistant
            };
            let content = &item["content"];
            let images = paths.blocks(content);
            let text = item["text"].as_str().map(str::to_owned).unwrap_or_else(|| {
                content
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|p| matches!(p["type"].as_str(), Some("Text" | "text")))
                    .filter_map(|p| {
                        let mut text = p["text"].as_str()?.to_owned();
                        if role == ChatRole::User && !images.is_empty() {
                            remove_codex_markers(&mut text, p);
                        }
                        Some(text)
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            });
            (role, text, images, Format::Completed)
        }
        ("event_msg", "agent_message" | "user_message") => {
            let role = if kind == "user_message" {
                ChatRole::User
            } else {
                ChatRole::Assistant
            };
            let images = paths.legacy(payload);
            let mut text = payload["message"].as_str().unwrap_or_default().to_owned();
            if role == ChatRole::User && !images.is_empty() {
                remove_codex_markers(&mut text, payload);
            }
            (role, text, images, Format::Legacy)
        }
        ("response_item", "message") => {
            let role = match payload["role"].as_str()? {
                "user" => ChatRole::User,
                "assistant" if payload["channel"] != "analysis" => ChatRole::Assistant,
                _ => return None,
            };
            // Raw input text can include injected system instructions. Only the
            // public events above supply user-visible text.
            (
                role,
                String::new(),
                paths.blocks(&payload["content"]),
                Format::ResponseImages,
            )
        }
        ("response_item", "function_call_output" | "custom_tool_call_output")
        | ("event_msg", "mcp_tool_call_end") => {
            let output = if kind == "mcp_tool_call_end" {
                &payload["result"]["Ok"]["content"]
            } else {
                &payload["output"]
            };
            let images = paths.blocks(output);
            return (!images.is_empty()).then(|| {
                (
                    ChatMessage {
                        role: ChatRole::Assistant,
                        text: String::new(),
                        images,
                    },
                    Format::Tool,
                    payload["call_id"].as_str(),
                )
            });
        }
        ("response_item", "image_generation_call")
        | ("event_msg", "image_generation_end")
        | ("event_msg", "item_completed")
            if kind != "item_completed"
                || matches!(
                    item["type"].as_str(),
                    Some("ImageGeneration" | "imageGeneration")
                ) =>
        {
            let generated = if kind == "item_completed" {
                item
            } else {
                payload
            };
            if generated["status"] == "failed" {
                return None;
            }
            let call = generated["call_id"]
                .as_str()
                .or_else(|| generated["id"].as_str());
            return Some((
                ChatMessage {
                    role: ChatRole::Assistant,
                    text: String::new(),
                    images: vec![paths.generated(generated)],
                },
                Format::Generated,
                call,
            ));
        }
        _ => return None,
    };
    Some((ChatMessage { role, text, images }, format, None))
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
    fn completed_reply_preserves_full_text_and_distinguishes_identical_turns() {
        let mut reader = Reader::default();
        let text = "验".repeat(MAX_TEXT);
        for turn in ["turn-one", "turn-two"] {
            for payload in [
                json!({"type":"task_started"}),
                json!({"type":"agent_message","phase":"commentary","message":"Working"}),
                json!({"type":"agent_reasoning","text":"private"}),
                json!({"type":"task_complete","turn_id":turn,"last_agent_message":text}),
            ] {
                reader.event(FIRST, &json!({"type":"event_msg","payload":payload}));
            }
            let reply = reader.last_reply.as_ref().unwrap();
            assert_eq!(reply.id, turn);
            assert_eq!(reply.text, text);
        }
        for payload in [
            json!({"type":"task_started"}),
            json!({"type":"agent_message","phase":"final_answer","message":"incomplete"}),
            json!({"type":"turn_aborted"}),
            json!({"type":"task_complete"}),
        ] {
            reader.event(FIRST, &json!({"type":"event_msg","payload":payload}));
        }
        assert_eq!(reader.last_reply.unwrap().id, "turn-two");
    }

    #[test]
    fn merges_user_image_representations_and_shows_tool_images_without_private_text() {
        let mut reader = Reader::default();
        let data = super::super::images::SAMPLE_PNG;
        let url = format!("data:image/png;base64,{data}");
        let raw = json!({"type":"response_item","payload":{"type":"message","role":"user","content":[
            {"type":"input_text","text":"internal context"}, {"type":"input_image","image_url":url}]}});
        assert!(reader.event(FIRST, &raw));
        assert!(reader.event(FIRST, &completed(FIRST, "UserMessage", "查看附件")));
        let legacy = json!({"type":"event_msg","payload":{"type":"user_message","message":"查看附件","images":[url]}});
        reader.event(FIRST, &legacy);
        assert_eq!(reader.messages.len(), 1);
        assert_eq!(reader.messages[0].text, "查看附件");
        assert_eq!(reader.messages[0].images.len(), 1);
        assert!(reader.messages[0].images[0].decode_preview().is_some());

        let output = json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"tool","output":[
            {"type":"input_text","text":"private log"}, {"type":"input_image","image_url":url}]}});
        assert!(reader.event(FIRST, &output));
        let generated = json!({"type":"event_msg","payload":{"type":"image_generation_end","call_id":"gen","result":data,"revised_prompt":"private"}});
        let duplicate = json!({"type":"response_item","payload":{"type":"image_generation_call","id":"gen","status":"completed","result":data}});
        assert!(reader.event(FIRST, &generated));
        reader.event(FIRST, &duplicate);
        assert_eq!(reader.messages.len(), 3);
        for msg in &reader.messages[1..] {
            assert_eq!(msg.role, ChatRole::Assistant);
            assert_eq!(msg.text, "");
            assert!(msg.images[0].decode_preview().is_some());
        }
    }

    #[test]
    fn native_image_paths_and_markers_are_replaced_by_inline_previews() {
        let data = super::super::images::SAMPLE_PNG;
        let url = format!("data:image/png;base64,{data}");
        let text = "[Image #1] [Image #2]查看 [Image #1] 的区别";
        let raw = json!({"type":"response_item", "payload":{"type":"message","role":"user","content":[
            {"type":"input_text","text":"<image name=[Image #1] path=\"/private/secret.png\">"},
            {"type":"input_image","image_url":url}, {"type":"input_text","text":"</image>"},
            {"type":"input_image","image_url":url}, {"type":"input_text","text":text}]}});
        let public = json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[
            {"type":"local_image","path":"/private/secret.png"},{"type":"local_image","path":"/private/other.png"},
            {"type":"text","text":text,"text_elements":[
                {"byte_range":{"start":0,"end":10},"placeholder":"[Image #1]"},
                {"byte_range":{"start":11,"end":21},"placeholder":"[Image #2]"}]}]}}});
        let mut reader = Reader::default();
        reader.event(FIRST, &raw);
        reader.event(FIRST, &public);
        assert_eq!(reader.messages.len(), 1);
        assert_eq!(reader.messages[0].text, "查看 [Image #1] 的区别");
        assert_eq!(reader.messages[0].images.len(), 2);
        assert!(reader.messages[0]
            .images
            .iter()
            .all(|i| i.decode_preview().is_some()));
        assert!(!serde_json::to_string(&reader.messages)
            .unwrap()
            .contains("secret.png"));
    }

    #[test]
    fn saved_image_from_project_is_resolved_on_the_endpoint() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let project = tempfile::tempdir().unwrap();
        let image = project.path().join("output.png");
        std::fs::write(
            &image,
            STANDARD.decode(super::super::images::SAMPLE_PNG).unwrap(),
        )
        .unwrap();
        let mut reader = Reader::new(Some(project.path().to_owned()));
        let event = json!({"type":"event_msg","payload":{"type":"item_completed","item":{
            "type":"ImageGeneration","id":"g","file_id":"opaque","saved_path":image,"status":"completed"}}});
        assert!(reader.event(FIRST, &event));
        let json = serde_json::to_string(&reader.messages[0]).unwrap();
        assert!(!json.contains("output.png"));
        let remote: ChatMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(remote.images[0].width, 2);
        assert!(remote.images[0].decode_preview().is_some());
    }

    #[test]
    fn generated_files_use_the_bound_rollouts_custom_codex_home() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let home = tempfile::tempdir().unwrap();
        let sessions = home.path().join("sessions").join("2026/12/03");
        std::fs::create_dir_all(&sessions).unwrap();
        let path = sessions.join(format!("rollout-date-{FIRST}.jsonl"));
        std::fs::write(
            &path,
            format!(
                "{}\n",
                json!({"type":"session_meta","payload":{"source":"cli","id":FIRST}})
            ),
        )
        .unwrap();
        let mut reader = Reader::default();
        reader.select(vec![path], None);
        for (thread, expected) in [(FIRST, true), (OTHER, false)] {
            let generated = home.path().join("generated_images").join(thread);
            std::fs::create_dir_all(&generated).unwrap();
            let path = generated.join("ig.png");
            std::fs::write(
                &path,
                STANDARD.decode(super::super::images::SAMPLE_PNG).unwrap(),
            )
            .unwrap();
            reader.event(FIRST, &json!({"type":"event_msg","payload":{"type":"image_generation_end","call_id":thread,"saved_path":path}}));
            assert_eq!(
                reader.messages.last().unwrap().images[0]
                    .decode_preview()
                    .is_some(),
                expected
            );
        }
    }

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
                text: "你好".into(),
                images: Vec::new(),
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
                text: "一\n二".into(),
                images: Vec::new(),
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
