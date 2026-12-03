//! Follow only the conversation selected by this agy TUI or its pane hook.
//! A workspace may have several active conversations, including subagents.
use super::{
    files, images, rollout, ChatMessage, ChatOption, ChatProvider, ChatQuestion, ChatRole, Jsonl,
    Process, State, TurnPreview,
};
use crate::render_signal::RenderSignal;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::Notify;

type Report = (Process, String, Option<PathBuf>);

const LOGS: &str = ".system_generated/logs";
const FULL: &str = "transcript_full.jsonl";
const COMPACT: &str = "transcript.jsonl";

pub(super) fn transcript_matches(path: &Path, id: &str) -> bool {
    path.is_absolute()
        && rollout::valid_uuid(id)
        && [FULL, COMPACT]
            .iter()
            .any(|name| path.ends_with(Path::new("brain").join(id).join(LOGS).join(name)))
}

#[derive(Default)]
pub(super) struct Conversation {
    pub(super) archive: Option<super::history::Capture>,
    pub(super) messages: Vec<ChatMessage>,
    active: bool,
    record_number: u64,
    last_reply: Option<crate::api::schema::AgentCompletedReply>,
    questions: Vec<ChatQuestion>,
    question_result_step: Option<u64>,
}

impl Conversation {
    pub(super) fn event(&mut self, record: &Value, directory: &Path, cwd: Option<&Path>) -> bool {
        self.record_number += 1;
        let content = record["content"].as_str().unwrap_or_default();
        let (role, mut text) = match (record["source"].as_str(), record["type"].as_str()) {
            (Some("USER_EXPLICIT"), Some("USER_INPUT")) => {
                self.questions.clear();
                self.active = true;
                let text =
                    if let Some(wrapped) = content.trim_start().strip_prefix("<USER_REQUEST>") {
                        // A prompt can itself contain a literal closing tag.
                        let request = wrapped
                            .rsplit_once("</USER_REQUEST>")
                            .map_or("", |(request, _)| request);
                        let request = request.strip_prefix('\n').unwrap_or(request);
                        request.strip_suffix('\n').unwrap_or(request)
                    } else if content.trim_start().starts_with("<ADDITIONAL_METADATA>")
                        || content.trim_start().starts_with("<USER_SETTINGS_CHANGE>")
                    {
                        ""
                    } else {
                        content
                    };
                (ChatRole::User, text.to_owned())
            }
            (Some("MODEL"), Some("PLANNER_RESPONSE")) => {
                let pending = questions(record);
                self.question_result_step = pending.as_ref().map(|(step, _)| *step);
                self.questions = pending.map(|(_, questions)| questions).unwrap_or_default();
                self.active = record["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty());
                if !self.active && record["status"] == "DONE" && !content.trim().is_empty() {
                    let id = record["step_index"]
                        .as_u64()
                        .map(|step| format!("step-{step}"))
                        .unwrap_or_else(|| format!("record-{}", self.record_number));
                    self.last_reply = Some(crate::api::schema::AgentCompletedReply {
                        id,
                        text: content.to_owned(),
                    });
                }
                (ChatRole::Assistant, content.to_owned())
            }
            (Some("SYSTEM"), Some("ERROR_MESSAGE")) => {
                self.questions.clear();
                self.active = false;
                // Native errors can contain request URLs, headers and local paths.
                let message = "Antigravity 遇到错误，请在终端查看详情。";
                if self
                    .messages
                    .last()
                    .is_some_and(|last| last.role == ChatRole::Activity && last.text == message)
                {
                    return true;
                }
                (ChatRole::Activity, message.to_owned())
            }
            (Some("MODEL"), Some("GENERIC"))
                if !self.questions.is_empty()
                    && self.question_result_step == record["step_index"].as_u64() =>
            {
                let questions = std::mem::take(&mut self.questions);
                // The native result starts with timestamps. Project only complete,
                // numbered answers to the exact questions waiting in this turn.
                let answers = content
                    .lines()
                    .filter(|line| {
                        !line.starts_with("Created At: ") && !line.starts_with("Completed At: ")
                    })
                    .take(questions.len() + 1)
                    .collect::<Vec<_>>();
                if answers.len() != questions.len() {
                    return true;
                }
                let text = questions
                    .iter()
                    .zip(answers)
                    .enumerate()
                    .map(|(i, (q, line))| {
                        let answer = line.strip_prefix(&format!("A{}: ", i + 1))?;
                        Some(format!("{}\n{}", q.question, answer))
                    })
                    .collect::<Option<Vec<_>>>();
                let Some(text) = text else { return true };
                (ChatRole::User, text.join("\n\n"))
            }
            _ => return false,
        };
        let mut media = record["media"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| {
                item["mime_type"]
                    .as_str()
                    .is_some_and(|mime| mime.starts_with("image/"))
            })
            .take(images::MAX_IMAGES)
            .map(|item| {
                item["uri"]
                    .as_str()
                    .and_then(|uri| images::agy_upload(directory, uri))
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>();
        if role == ChatRole::Assistant {
            images::ImagePaths {
                cwd,
                codex_thread: None,
            }
            .markdown(&mut text, &mut media);
        }
        if !text.trim().is_empty() || !media.is_empty() {
            if self.archive.is_none() {
                rollout::limit_text(&mut text);
            }
            rollout::push_message(
                &mut self.messages,
                ChatMessage {
                    role,
                    text,
                    images: media,
                },
                self.archive.as_mut(),
            );
        }
        true
    }
}

fn questions(record: &Value) -> Option<(u64, Vec<ChatQuestion>)> {
    let step = record["step_index"].as_u64()?;
    let calls = record["tool_calls"].as_array()?;
    let (call_index, call) = calls
        .iter()
        .enumerate()
        .find(|(_, call)| call["name"] == "ask_question")?;
    let field = &call["args"]["questions"];
    // The compact transcript serializes the same array into a JSON string.
    let parsed;
    let list = if let Some(encoded) = field.as_str() {
        parsed = serde_json::from_str::<Value>(encoded).ok()?;
        parsed.as_array()?
    } else {
        field.as_array()?
    };
    if !(1..=32).contains(&list.len()) {
        return None;
    }
    let questions = list
        .iter()
        .enumerate()
        .map(|(i, value)| {
            let question = value["question"]
                .as_str()
                .filter(|q| !q.trim().is_empty() && q.len() <= 4096)?;
            let choices = value["options"].as_array()?;
            if !(1..=64).contains(&choices.len()) {
                return None;
            }
            let options = choices
                .iter()
                .map(|choice| {
                    let label = choice
                        .as_str()
                        .filter(|s| !s.trim().is_empty() && s.len() <= 512)?;
                    Some(ChatOption {
                        label: label.to_owned(),
                        description: String::new(),
                        row: None,
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            Some(ChatQuestion {
                id: format!("agy:{step}:{call_index}:{i}"),
                header: format!("Question {}/{}", i + 1, list.len()),
                question: question.to_owned(),
                options,
                multi_select: value["is_multi_select"] == true,
                ..ChatQuestion::default()
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some((step.checked_add(call_index as u64 + 1)?, questions))
}

// agy keeps its foreground conversation's presence file open. Background
// conversations restored by the same PID have their own hooks but no open lock.
fn presence_id(path: &Path) -> Option<&str> {
    if path.extension()? != "lock" || path.parent()?.file_name()? != "presence" {
        return None;
    }
    path.file_stem()?
        .to_str()
        .filter(|id| rollout::valid_uuid(id))
}

fn presence_files(pid: u32) -> Vec<PathBuf> {
    let mut files = files::matching_files(pid, |path| presence_id(path).is_some());
    files.sort_unstable();
    files.dedup();
    files
}

pub(crate) fn antigravity_presence_id(pid: u32) -> Option<String> {
    let files = presence_files(pid);
    let [path] = files.as_slice() else {
        return None;
    };
    presence_id(path).map(str::to_owned)
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Source {
    id: Option<String>,
    presence: Vec<PathBuf>,
    reported_id: Option<String>,
    observed_presence: bool,
}

impl Source {
    pub(super) fn current(&self, process: Process, report: Option<&Report>) -> bool {
        self.presence == presence_files(process.pid)
            && (self.observed_presence || self.reported_id.as_ref() == report.map(|r| &r.1))
    }

    fn select(&mut self, presence: Vec<PathBuf>, report: Option<&Report>) -> Option<PathBuf> {
        self.observed_presence |= !presence.is_empty();
        self.presence = presence;
        self.reported_id = report.map(|r| r.1.clone());
        let (id, root) = match self.presence.as_slice() {
            [lock] => (presence_id(lock), lock.parent().and_then(Path::parent)),
            [] if !self.observed_presence => (report.map(|r| r.1.as_str()), None),
            _ => (None, None),
        };
        self.id = id.map(str::to_owned);
        let id = id?;
        if let Some(path) = report.filter(|r| r.1 == id).and_then(|r| r.2.as_ref()) {
            return Some(path.clone());
        }
        let directory = root
            .map(Path::to_owned)
            .or_else(|| std::env::home_dir().map(|p| p.join(".gemini/antigravity-cli")))?
            .join("brain")
            .join(id)
            .join(LOGS);
        let full = directory.join(FULL);
        Some(if full.is_file() {
            full
        } else {
            directory.join(COMPACT)
        })
    }
}

#[derive(Default)]
struct Reader {
    source: Source,
    path: Option<PathBuf>,
    tail: Jsonl,
    conversation: Conversation,
    cwd: Option<PathBuf>,
}

impl Reader {
    fn poll(&mut self, presence: Vec<PathBuf>, report: Option<&Report>) -> (bool, bool) {
        let path = self.source.select(presence, report);
        let changed = self.path != path;
        if changed {
            self.path = path;
            self.tail = Jsonl::default();
            self.conversation = Conversation::default();
        }
        let Some(path) = &self.path else {
            return (changed, false);
        };
        let Some(directory) = path.ancestors().nth(3) else {
            return (changed, false);
        };
        let (read, more) = self
            .tail
            .read(path, |record| match record {
                Some(record) => self
                    .conversation
                    .event(record, directory, self.cwd.as_deref()),
                None => {
                    self.conversation = Conversation::default();
                    true
                }
            })
            .unwrap_or_default();
        (changed || read, more)
    }
}

pub(super) async fn follow(
    process: Process,
    owner: Weak<Mutex<State>>,
    dirty: Arc<RenderSignal>,
    wake: Arc<Notify>,
    content_seq: Arc<std::sync::atomic::AtomicU64>,
) {
    let mut indexed = super::history::Registration::default();
    let mut revision = 0;
    let mut reader = Reader {
        cwd: crate::platform::process_cwd(process.pid),
        ..Reader::default()
    };
    loop {
        let Some(shared) = owner.upgrade() else {
            return;
        };
        let report = shared
            .lock()
            .unwrap()
            .reported
            .clone()
            .filter(|r| r.0 == process);
        drop(shared);
        let Ok((next, changed, pending)) = tokio::task::spawn_blocking(move || {
            let (changed, pending) = reader.poll(presence_files(process.pid), report.as_ref());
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
            if !state.live.as_ref().is_some_and(|live| {
                live.process == process && live.chat.provider == ChatProvider::Antigravity
            }) {
                return;
            }
            let source = &reader.source;
            if source.id.is_none() && state.binding.last_session.take().is_some() {
                state.binding.generation += 1;
            }
            let binding = ChatProvider::Antigravity
                .binding(state.binding.bind(process, source.id.as_deref()));
            let live = state.live.as_mut().unwrap();
            let rebound = live.chat.binding != binding;
            live.chat.binding = binding;
            live.agy_source = Some(source.clone());
            live.update_reply(
                source.id.as_deref(),
                reader.conversation.last_reply.as_ref(),
                pending,
            );
            live.ready = !pending && source.presence.len() <= 1;
            let preview = if reader.conversation.active {
                TurnPreview::StatusOnly
            } else {
                TurnPreview::Inactive
            };
            let turn_changed = live.update_turn(preview, rebound, &reader.conversation.messages);
            if changed {
                live.chat.messages.clone_from(&reader.conversation.messages);
            }
            if live.questions != reader.conversation.questions {
                live.questions.clone_from(&reader.conversation.questions);
                live.question_page.current = None;
            }
            live.question_cursor = if !live.questions.is_empty() && reader.tail.complete() {
                reader.path.clone().map(|p| (p, reader.tail.offset))
            } else {
                None
            };
            let current = content_seq.load(std::sync::atomic::Ordering::Acquire);
            let screen_changed = current != revision && !live.questions.is_empty();
            revision = current;
            let registration = indexed.source(
                &live.chat.binding,
                source.id.as_deref().zip(reader.path.as_deref()),
            );
            if changed || rebound || turn_changed || screen_changed {
                state.revision += 1;
                dirty.request_generic();
                wake.notify_one();
            }
            registration
        };
        indexed
            .save(ChatProvider::Antigravity, source, reader.cwd.as_deref())
            .await;
        tokio::time::sleep(Duration::from_millis(if pending { 25 } else { 200 })).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde_json::json;
    use std::io::Write;

    const FIRST: &str = "12345678-1234-1234-1234-123456789abc";
    const OTHER: &str = "87654321-1234-1234-1234-123456789abc";

    fn row(source: &str, kind: &str, content: &str) -> Value {
        json!({"step_index":0,"source":source,"type":kind,"status":"DONE","content":content})
    }

    #[test]
    fn projects_user_text_images_and_public_model_responses() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("brain").join(FIRST);
        let uploads = dir.join(".user_uploaded");
        std::fs::create_dir_all(&uploads).unwrap();
        let name = "uploaded_media_1796269743252.png";
        let image = uploads.join(name);
        std::fs::write(&image, STANDARD.decode(images::SAMPLE_PNG).unwrap()).unwrap();
        let foreign = temp.path().join(name);
        std::fs::copy(&image, &foreign).unwrap();
        let mut conversation = Conversation::default();
        let mut user = row("USER_EXPLICIT", "USER_INPUT", "<USER_REQUEST>\n第一行\n第二行\n</USER_REQUEST>\n<ADDITIONAL_METADATA>private</ADDITIONAL_METADATA>");
        user["media"] =
            json!([{"mime_type":"image/png","uri":image},{"mime_type":"image/png","uri":foreign}]);
        conversation.event(&user, &dir, None);
        assert_eq!(conversation.messages[0].text, "第一行\n第二行");
        assert!(conversation.messages[0].images[0]
            .decode_preview()
            .is_some());
        assert_eq!(
            conversation.messages[0].images[1],
            images::ChatImage::default()
        );
        assert!(conversation.active);
        conversation.event(&row("SYSTEM", "CHECKPOINT", "internal summary"), &dir, None);
        let tool = json!({"source":"MODEL","type":"PLANNER_RESPONSE","tool_calls":[{"name":"read_file","args":{"path":"internal"}}],"thinking":"private"});
        conversation.event(&tool, &dir, None);
        assert!(conversation.active);
        conversation.event(&row("MODEL", "GENERIC", "private output"), &dir, None);
        conversation.event(
            &row("MODEL", "PLANNER_RESPONSE", "Visible reply"),
            &dir,
            None,
        );
        assert!(!conversation.active);
        let reply = conversation.last_reply.clone().unwrap();
        assert_eq!(reply.text, "Visible reply");
        let mut streaming = row("MODEL", "PLANNER_RESPONSE", "partial");
        streaming["status"] = json!("RUNNING");
        conversation.event(&streaming, &dir, None);
        assert_eq!(conversation.last_reply.unwrap(), reply);
        assert_eq!(conversation.messages.len(), 3);
        assert_eq!(conversation.messages[1].role, ChatRole::Assistant);
        assert_eq!(conversation.messages[1].text, "Visible reply");
    }

    #[test]
    fn reports_failed_turns_without_copying_internal_diagnostics() {
        let dir = Path::new(".");
        let mut conversation = Conversation::default();
        conversation.event(&row("USER_EXPLICIT", "USER_INPUT", "test"), dir, None);
        let error = json!({"source":"SYSTEM","type":"ERROR_MESSAGE","status":"DONE","error":"internal endpoint and account information"});
        conversation.event(&error, dir, None);
        conversation.event(&error, dir, None);
        assert!(!conversation.active);
        assert!(conversation.last_reply.is_none());
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(conversation.messages[1].role, ChatRole::Activity);
        assert_eq!(
            conversation.messages[1].text,
            "Antigravity 遇到错误，请在终端查看详情。"
        );
    }

    #[test]
    fn follows_only_the_foreground_lock_and_resets_on_switch() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let lock_dir = directory.join("presence");
        let lock = lock_dir.join(format!("{FIRST}.lock"));
        let other_lock = lock_dir.join(format!("{OTHER}.lock"));
        let logs = directory.join("brain").join(FIRST).join(LOGS);
        std::fs::create_dir_all(&logs).unwrap();
        let full = logs.join(FULL);
        let mut transcript = std::fs::File::create(&full).unwrap();
        write!(
            transcript,
            "{}",
            row("USER_EXPLICIT", "USER_INPUT", "first")
        )
        .unwrap();
        let report = (
            Process {
                pid: 42,
                started: 11,
            },
            OTHER.to_owned(),
            None,
        );
        let mut reader = Reader::default();
        reader.poll(vec![lock.clone()], Some(&report));
        assert_eq!(reader.source.id.as_deref(), Some(FIRST));
        assert_eq!(reader.path.as_deref(), Some(full.as_path()));
        assert!(reader.conversation.messages.is_empty());
        writeln!(transcript).unwrap();
        reader.poll(vec![lock.clone()], Some(&report));
        assert_eq!(reader.conversation.messages[0].text, "first");
        let replacement = logs.join("rewritten");
        std::fs::write(
            &replacement,
            format!("{}\n", row("USER_EXPLICIT", "USER_INPUT", "other")),
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(86400))
            .unwrap();
        drop(transcript);
        std::fs::rename(replacement, &full).unwrap();
        reader.poll(vec![lock.clone()], Some(&report));
        assert_eq!(reader.conversation.messages.len(), 1);
        assert_eq!(reader.conversation.messages[0].text, "other");

        reader.poll(vec![lock, other_lock.clone()], Some(&report));
        assert!(reader.path.is_none());
        assert!(reader.conversation.messages.is_empty());
        reader.poll(vec![], Some(&report));
        assert!(reader.path.is_none());
        reader.poll(vec![other_lock], None);
        assert_eq!(reader.source.id.as_deref(), Some(OTHER));
    }

    #[test]
    fn full_and_compact_questions_share_ids_and_resolve_to_visible_answers() {
        let dir = Path::new(".");
        let values = json!([
            {"question":"Choose the color?", "options":["Blue","Green"]},
            {"question":"Select the shapes?", "options":["Circle","Square"], "is_multi_select":true}
        ]);
        let mut conversation = Conversation::default();
        let mut ask = json!({"source":"MODEL","type":"PLANNER_RESPONSE", "step_index":1,"tool_calls":[{"name":"ask_question","args":{"questions":values}}]});
        conversation.event(&ask, dir, None);
        let full = conversation.questions.clone();
        assert_eq!(full.len(), 2);
        assert_eq!(full[0].header, "Question 1/2");
        assert!(full[1].multi_select);
        ask["tool_calls"][0]["args"]["questions"] = json!(values.to_string());
        conversation.event(&ask, dir, None);
        assert_eq!(conversation.questions, full);
        let mut result = row(
            "MODEL",
            "GENERIC",
            "Created At: timestamp\nCompleted At: timestamp\nA1: Green\nA2: Square, Oval",
        );
        result["step_index"] = json!(2);
        conversation.event(&result, dir, None);
        assert!(conversation.questions.is_empty());
        assert_eq!(conversation.messages[0].role, ChatRole::User);
        assert_eq!(
            conversation.messages[0].text,
            "Choose the color?\nGreen\n\nSelect the shapes?\nSquare, Oval"
        );
    }

    #[test]
    fn hook_paths_match_only_the_bound_conversation() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("brain").join(FIRST);
        assert!(transcript_matches(&directory.join(LOGS).join(FULL), FIRST));
        assert!(transcript_matches(
            &directory.join(LOGS).join(COMPACT),
            FIRST
        ));
        assert!(!transcript_matches(&directory.join(LOGS).join(FULL), OTHER));
        assert!(!transcript_matches(&directory.join(FULL), FIRST));
        assert!(!transcript_matches(
            &directory.join(LOGS).join("private.json"),
            FIRST
        ));
    }
}
