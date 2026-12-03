//! Project the visible conversation for the foreground CLI in each pane.
mod antigravity;
pub(crate) use antigravity::antigravity_presence_id;
mod claude;
pub(crate) mod history;
mod images;
pub use images::ChatImage;
mod jsonl;
use jsonl::Jsonl;
mod daemon;
mod files;
mod resume;
mod rollout;
mod settings;
pub(crate) use rollout::{fit_previews, valid_uuid as valid_session_id};

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::detect::Agent;
use crate::render_signal::RenderSignal;

#[derive(
    Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
pub enum ChatProvider {
    #[default]
    Codex,
    Claude,
    Antigravity,
}

impl ChatProvider {
    /// Canonical provider name used in history records and API requests.
    pub fn key(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Antigravity => "antigravity",
        }
    }

    /// Resolve a provider name returned by the history index.
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "codex" => Some(Self::Codex),
            "claude" => Some(Self::Claude),
            "antigravity" => Some(Self::Antigravity),
            _ => None,
        }
    }

    pub(crate) fn matches_source(self, path: &std::path::Path, id: &str) -> bool {
        path.is_absolute()
            && match self {
                Self::Codex => rollout::rollout_id(path) == Some(id),
                Self::Claude => claude::transcript_matches(path, id),
                Self::Antigravity => antigravity::transcript_matches(path, id),
            }
    }

    pub(crate) fn locate_history(self, original: &std::path::Path, id: &str) -> Option<PathBuf> {
        if !self.matches_source(original, id) {
            return None;
        }
        if original.is_file() {
            return Some(original.to_owned());
        }
        match self {
            Self::Codex => {
                let sessions = original.ancestors().find(|p| {
                    p.file_name()
                        .is_some_and(|n| n == "sessions" || n == "archived_sessions")
                })?;
                let home = sessions.parent()?;
                let archived = home.join("archived_sessions").join(original.file_name()?);
                if archived.is_file() {
                    Some(archived)
                } else {
                    daemon::rollout_for_thread(home, id)
                        .ok()
                        .flatten()
                        .filter(|p| p.is_file())
                }
            }
            Self::Claude => {
                let projects = original
                    .ancestors()
                    .find(|p| p.file_name().is_some_and(|n| n == "projects"))?;
                claude::locate(projects.parent()?, id, None)
            }
            Self::Antigravity => ["transcript_full.jsonl", "transcript.jsonl"]
                .iter()
                .map(|name| original.with_file_name(name))
                .find(|p| p.is_file()),
        }
    }

    pub(crate) fn from_binding(binding: &str) -> Self {
        if binding.starts_with("claude:") {
            Self::Claude
        } else if binding.starts_with("agy:") {
            Self::Antigravity
        } else {
            Self::Codex
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude Code",
            Self::Antigravity => "Antigravity",
        }
    }

    fn binding(self, id: String) -> String {
        match self {
            Self::Codex => id,
            Self::Claude => format!("claude:{id}"),
            Self::Antigravity => format!("agy:{id}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub enum ChatRole {
    User,
    Assistant,
    Activity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ChatImage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatOption {
    pub(crate) label: String,
    pub(crate) description: String,
    #[serde(default)]
    pub(crate) row: Option<u16>,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatQuestion {
    #[serde(default)]
    pub(crate) multi_select: bool,
    #[serde(default)]
    pub(crate) checked: Vec<usize>,
    #[serde(default)]
    pub(crate) custom_option: Option<usize>,
    #[serde(default)]
    pub(crate) advance_option: Option<usize>,
    pub(crate) id: String,
    pub(crate) header: String,
    pub(crate) question: String,
    pub(crate) options: Vec<ChatOption>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CodexChat {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) control: Option<crate::api::schema::AgentControlState>,
    #[serde(default)]
    pub(crate) thinking: bool,
    #[serde(default)]
    pub(crate) supports_image_input: bool,
    #[serde(default)]
    pub(crate) supports_file_input: bool,
    #[serde(default)]
    pub(crate) provider: ChatProvider,
    pub(crate) binding: String,
    pub(crate) messages: Vec<ChatMessage>,
    #[serde(default)]
    pub(crate) question: Option<ChatQuestion>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnPreview {
    Inactive,
    PlainReply,
    StatusOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Process {
    pid: u32,
    started: u64,
}

impl Process {
    fn new(pid: u32) -> Option<Self> {
        Some(Self {
            pid,
            started: crate::platform::process_start_token(pid)?,
        })
    }
}

// Keep the first binding while Codex lazily creates its rollout on the first turn.
// A later /new or /resume in the same PID must invalidate the old composer.
#[derive(Default)]
struct SessionBinding {
    process: Option<Process>,
    last_session: Option<String>,
    generation: u64,
}

impl SessionBinding {
    fn bind(&mut self, process: Process, session: Option<&str>) -> String {
        if self.process != Some(process) {
            self.process = Some(process);
            self.last_session = None;
            self.generation += 1;
        }
        if let Some(session) = session {
            if self.last_session.as_deref().is_some_and(|id| id != session) {
                self.generation += 1;
            }
            if self.last_session.as_deref() != Some(session) {
                self.last_session = Some(session.to_owned());
            }
        }
        format!("{}-{}-{}", process.pid, process.started, self.generation)
    }
}

#[derive(Default)]
struct QuestionPage {
    // Claude initially renders a permission widget before accepting its digit shortcuts.
    claude_input_ready_at: Option<Instant>,
    current: Option<String>,
    generation: u64,
    submitted: bool,
}

impl QuestionPage {
    fn claude_keyboard_ready(&mut self, now: Instant) -> bool {
        if self.claude_input_ready_at.is_some_and(|ready| now >= ready) {
            self.claude_input_ready_at = None;
            return true;
        }
        false
    }

    fn present(&mut self, native_id: &str) -> String {
        if self.current.as_deref() != Some(native_id) {
            self.current = Some(native_id.to_owned());
            self.generation += 1;
            self.submitted = false;
        }
        format!("{native_id}:{}", self.generation)
    }
}

#[derive(Default)]
pub(crate) struct Inspection {
    pub codex_thread_started: bool,
    pub session_id: Option<String>,
    pub last_reply: Option<crate::api::schema::AgentCompletedReply>,
    pub question: Option<String>,
    pub busy: bool,
}

struct Live {
    codex_settings: settings::Settings,
    codex_thread_started: bool,
    session_id: Option<String>,
    last_reply: Option<crate::api::schema::AgentCompletedReply>,
    process: Process,
    chat: CodexChat,
    candidates: Vec<PathBuf>,
    preview: TurnPreview,
    submitted_at: Option<Instant>,
    questions: Vec<ChatQuestion>,
    question_page: QuestionPage,
    question_cursor: Option<(PathBuf, u64)>,
    ready: bool,
    daemon_cursor: Option<(PathBuf, u64)>,
    claude_source: Option<claude::Source>,
    agy_source: Option<antigravity::Source>,
    work: tokio::task::AbortHandle,
}

impl Live {
    fn update_reply(
        &mut self,
        session_id: Option<&str>,
        reply: Option<&crate::api::schema::AgentCompletedReply>,
        catching_up: bool,
    ) {
        if self.session_id.as_deref() != session_id {
            self.session_id = session_id.map(str::to_owned);
            self.last_reply = None;
        }
        let reply = reply.filter(|_| !catching_up);
        if self.last_reply.as_ref() != reply {
            self.last_reply = reply.cloned();
        }
    }

    // Bridge the interval between PTY submission and the provider's first turn event.
    // Commands handled entirely by the native CLI may never create a turn.
    fn update_turn(
        &mut self,
        preview: TurnPreview,
        rebound: bool,
        messages: &[ChatMessage],
    ) -> bool {
        if self.submitted_at.is_some_and(|at| {
            preview != TurnPreview::Inactive
                || rebound
                || self.chat.messages != messages
                || at.elapsed() >= Duration::from_secs(5)
        }) {
            self.submitted_at = None;
        }
        self.preview = preview;
        let thinking = preview != TurnPreview::Inactive || self.submitted_at.is_some();
        std::mem::replace(&mut self.chat.thinking, thinking) != thinking
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.work.abort();
    }
}

#[derive(Default)]
struct State {
    revision: u64,
    recording: Option<tempfile::TempDir>,
    binding: SessionBinding,
    live: Option<Live>,
    reported: Option<(Process, String, Option<PathBuf>)>,
}

#[derive(Clone, Default)]
pub(crate) struct Monitor(Arc<Mutex<State>>);

impl Monitor {
    pub(crate) fn for_command(_cmd: &mut portable_pty::CommandBuilder) -> Self {
        let monitor = Self::default();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            monitor.0.lock().unwrap().recording = daemon::configure(_cmd);
        }
        monitor
    }

    pub(crate) fn observe(
        &self,
        shell: u32,
        foreground: Option<(ChatProvider, u32)>,
        dirty: &Arc<RenderSignal>,
        wake: &Arc<Notify>,
        content_seq: &Arc<std::sync::atomic::AtomicU64>,
    ) {
        let foreground =
            foreground.and_then(|(provider, pid)| Some((provider, Process::new(pid)?)));
        let mut state = self.0.lock().unwrap();
        if state
            .live
            .as_ref()
            .map(|live| (live.chat.provider, live.process))
            == foreground
        {
            return;
        }
        if let Some(previous) = state.live.take() {
            if Process::new(previous.process.pid) != Some(previous.process) {
                if let Some(dir) = &state.recording {
                    let file = dir.path().join(format!(
                        "{}-{}.jsonl",
                        previous.process.pid, previous.process.started
                    ));
                    let _ = std::fs::remove_file(file);
                }
            }
        }
        if let Some((provider, process)) = foreground {
            let owner = Arc::downgrade(&self.0);
            let dirty = dirty.clone();
            let wake = wake.clone();
            let recording = state
                .recording
                .as_ref()
                .and_then(|dir| dir.path().canonicalize().ok());
            let work = match provider {
                ChatProvider::Codex => tokio::spawn(follow(
                    shell,
                    process,
                    owner,
                    dirty,
                    wake,
                    recording,
                    content_seq.clone(),
                )),
                ChatProvider::Antigravity => tokio::spawn(antigravity::follow(
                    process,
                    owner,
                    dirty,
                    wake,
                    content_seq.clone(),
                )),
                ChatProvider::Claude => tokio::spawn(claude::follow(
                    process,
                    owner,
                    dirty,
                    wake,
                    content_seq.clone(),
                )),
            };
            let binding = provider.binding(state.binding.bind(process, None));
            state.live = Some(Live {
                codex_settings: Default::default(),
                codex_thread_started: false,
                session_id: None,
                last_reply: None,
                process,
                candidates: Vec::new(),
                preview: TurnPreview::Inactive,
                submitted_at: None,
                ready: state.binding.last_session.is_none(),
                daemon_cursor: None,
                claude_source: None,
                agy_source: None,
                questions: Vec::new(),
                question_page: QuestionPage::default(),
                question_cursor: None,
                chat: CodexChat {
                    control: None,
                    thinking: false,
                    supports_image_input: true,
                    supports_file_input: true,
                    provider,
                    binding,
                    messages: Vec::new(),
                    question: None,
                },
                work: work.abort_handle(),
            });
        }
        state.revision += 1;
        dirty.request_generic();
        wake.notify_one();
    }

    pub(crate) fn reported(
        &self,
        provider: ChatProvider,
        pid: u32,
        id: String,
        path: Option<PathBuf>,
    ) {
        if let Some(process) = Process::new(pid) {
            if provider != ChatProvider::Codex && !rollout::valid_uuid(&id) {
                return;
            }
            self.0.lock().unwrap().reported = Some((
                process,
                id.clone(),
                path.filter(|p| {
                    p.is_absolute()
                        && match provider {
                            ChatProvider::Codex => rollout::rollout_id(p) == Some(id.as_str()),
                            ChatProvider::Claude => claude::transcript_matches(p, &id),
                            ChatProvider::Antigravity => antigravity::transcript_matches(p, &id),
                        }
                }),
            ));
        }
    }

    pub(crate) fn submitted(&self, binding: &str) {
        let mut state = self.0.lock().unwrap();
        if let Some(live) = state
            .live
            .as_mut()
            .filter(|live| live.chat.binding == binding)
        {
            if live.preview == TurnPreview::Inactive {
                live.submitted_at = Some(Instant::now());
                if !live.chat.thinking {
                    live.chat.thinking = true;
                    state.revision += 1;
                }
            }
        }
    }

    pub(crate) fn binding_for_process(
        &self,
        provider: ChatProvider,
        pid: u32,
        started: u64,
    ) -> Option<String> {
        let state = self.0.lock().ok()?;
        let live = state.live.as_ref()?;
        (live.chat.provider == provider && live.process == Process { pid, started })
            .then(|| live.chat.binding.clone())
    }

    pub(crate) fn history_session(&self, binding: &str) -> Option<(&'static str, String)> {
        let state = self.0.lock().ok()?;
        let live = state
            .live
            .as_ref()
            .filter(|live| live.chat.binding == binding)?;
        Some((live.chat.provider.key(), live.session_id.clone()?))
    }

    pub(crate) fn current_binding(&self) -> Option<String> {
        self.0
            .lock()
            .ok()?
            .live
            .as_ref()
            .map(|live| live.chat.binding.clone())
    }

    pub(crate) fn snapshot(&self) -> Option<(CodexChat, TurnPreview, Vec<ChatQuestion>)> {
        self.0
            .lock()
            .unwrap()
            .live
            .as_ref()
            .map(|live| (live.chat.clone(), live.preview, live.questions.clone()))
    }

    pub(crate) fn present_question(
        &self,
        binding: &str,
        mut question: ChatQuestion,
    ) -> Option<ChatQuestion> {
        let mut state = self.0.lock().unwrap();
        let live = state.live.as_mut()?;
        if !live.ready
            || live.chat.binding != binding
            || !live.questions.iter().any(|q| q.id == question.id)
        {
            return None;
        }
        // A new checkbox state or review summary is a new native presentation.
        // Ignore terminal coordinates, which can change during a resize.
        let mut identity = question.id.clone();
        if live.chat.provider != ChatProvider::Codex {
            use std::hash::{DefaultHasher, Hash, Hasher};
            let mut state = DefaultHasher::new();
            question.question.hash(&mut state);
            question.checked.hash(&mut state);
            for option in &question.options {
                option.label.hash(&mut state);
            }
            identity.push_str(&format!(":{:x}", state.finish()));
        }
        let page = &mut live.question_page;
        if live.chat.provider == ChatProvider::Claude && page.current.is_none() {
            // Claude silently ignores keyboard choices just after AskUserQuestion opens.
            // Measure from the first matched native frame, not the earlier transcript event.
            page.claude_input_ready_at = Some(Instant::now() + Duration::from_secs(1));
        }
        question.id = page.present(&identity);
        page.claude_input_ready_at.is_none().then_some(question)
    }

    pub(crate) fn set_question_submitted(&self, binding: &str, id: &str, submitted: bool) -> bool {
        let mut state = self.0.lock().unwrap();
        let Some(live) = state.live.as_mut() else {
            return false;
        };
        // A left-side keyboard answer may complete the tool and open a new,
        // identically worded call before the next rollout poll. Do not send a
        // digit based on an earlier file cursor.
        if submitted
            && !live.question_cursor.as_ref().is_some_and(|(path, offset)| {
                path.metadata().is_ok_and(|meta| meta.len() == *offset)
            })
        {
            return false;
        }
        let page = &mut live.question_page;
        if live.chat.binding != binding
            || !live.ready
            || page.submitted == submitted
            || !page
                .current
                .as_ref()
                .is_some_and(|native| format!("{native}:{}", page.generation) == id)
        {
            return false;
        }
        page.submitted = submitted;
        true
    }

    pub(crate) fn codex_recorded_settings(
        &self,
    ) -> (Option<String>, Option<String>, Option<String>) {
        let state = self.0.lock().unwrap();
        let Some(live) = state
            .live
            .as_ref()
            .filter(|live| live.ready && live.chat.provider == ChatProvider::Codex)
        else {
            return (None, None, None);
        };
        (
            live.codex_settings.model.clone(),
            live.codex_settings.permission.clone(),
            live.codex_settings.effort.clone(),
        )
    }

    pub(crate) fn revision(&self) -> u64 {
        self.0.lock().unwrap().revision
    }

    pub(crate) fn active(&self) -> bool {
        self.0.lock().unwrap().live.is_some()
    }

    pub(crate) fn inspection(&self, shell: u32) -> Option<Inspection> {
        let binding = self.0.lock().unwrap().live.as_ref()?.chat.binding.clone();
        if !self.matches(&binding, shell) {
            return None;
        }
        let state = self.0.lock().unwrap();
        let live = state
            .live
            .as_ref()
            .filter(|live| live.chat.binding == binding && live.ready)?;
        Some(Inspection {
            codex_thread_started: live.codex_thread_started,
            session_id: live.session_id.clone(),
            last_reply: live.last_reply.clone(),
            question: live.questions.first().map(|q| q.question.clone()),
            busy: live.chat.thinking,
        })
    }

    pub(crate) fn matches(&self, binding: &str, shell: u32) -> bool {
        let Some((provider, process)) =
            foreground_chat(shell).and_then(|(provider, pid)| Some((provider, Process::new(pid)?)))
        else {
            return false;
        };
        let state = self.0.lock().unwrap();
        let Some(live) = &state.live else {
            return false;
        };
        if !live.ready
            || live.chat.provider != provider
            || live.process != process
            || live.chat.binding != binding
        {
            return false;
        }
        if provider == ChatProvider::Antigravity {
            return live.agy_source.as_ref().is_some_and(|source| {
                source.current(process, state.reported.as_ref().filter(|r| r.0 == process))
            });
        }
        if provider == ChatProvider::Claude {
            return live
                .claude_source
                .as_ref()
                .is_some_and(|source| source.current(process, state.reported.as_ref()));
        }
        if let Some((file, offset)) = &live.daemon_cursor {
            return daemon::still_current(file, *offset);
        }
        let Some(id) = &state.binding.last_session else {
            return true;
        };
        if state
            .reported
            .as_ref()
            .is_some_and(|(p, hinted, _)| *p == process && hinted != id)
        {
            return false;
        }
        // Verify the same open files synchronously before enqueuing user input.
        // A foreground CLI can switch threads without changing PID or process group.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let mut current = owned_files(shell, process);
            current.retain(|p| rollout::is_rollout(p));
            current.sort_unstable();
            current.dedup();
            return current == live.candidates && !current.is_empty();
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        true
    }
}

async fn follow(
    shell: u32,
    process: Process,
    owner: std::sync::Weak<Mutex<State>>,
    dirty: Arc<RenderSignal>,
    wake: Arc<Notify>,
    recording: Option<PathBuf>,
    content_seq: Arc<std::sync::atomic::AtomicU64>,
) {
    let mut indexed = history::Registration::default();
    let mut projected_revision = 0;
    let mut log = daemon::ClientLog::new(explicit_resume(shell, process.pid));
    let mut observed_switches = 0;
    let mut reader = rollout::Reader::new(crate::platform::process_cwd(process.pid));
    loop {
        let Some(state_owner) = owner.upgrade() else {
            break;
        };
        let report = state_owner
            .lock()
            .unwrap()
            .reported
            .as_ref()
            .filter(|(p, _, _)| *p == process)
            .cloned();
        drop(state_owner);
        let directory = recording.clone();
        let result = tokio::task::spawn_blocking(move || {
            let owned = owned_files(shell, process);
            let bound = directory
                .as_ref()
                .and_then(|dir| log.poll(dir, process, &owned));
            let daemon_bound = bound.is_some();
            let paths = if let Some(path) = bound {
                vec![path]
            } else {
                owned
                    .into_iter()
                    .filter(|p| rollout::is_rollout(p))
                    .collect::<Vec<_>>()
            };
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            let paths = paths
                .into_iter()
                .chain(report.as_ref().and_then(|(_, _, path)| path.clone()))
                .collect();
            // A UUID generated by this TUI is stronger evidence than a hook
            // inherited by a shared daemon from the client that started it.
            let hint = if daemon_bound {
                None
            } else {
                report.as_ref().map(|(_, id, _)| id.as_str())
            };
            let mut changed = reader.select(paths, hint);
            let (read_changes, pending) = reader.read().unwrap_or_default();
            changed |= read_changes;
            (reader, log, changed, pending, daemon_bound)
        })
        .await;
        let Ok((next, next_log, changed, pending, daemon_bound)) = result else {
            break;
        };
        reader = next;
        log = next_log;
        let source = {
            let Some(owner) = owner.upgrade() else {
                break;
            };
            let mut state = owner.lock().unwrap();
            if state
                .live
                .as_ref()
                .is_none_or(|live| live.process != process)
            {
                break;
            }
            // A native TUI reset proves that the old thread has been left,
            // even before the first turn materializes the new rollout.
            let switched = log.switches != observed_switches;
            if switched {
                observed_switches = log.switches;
                state.binding.last_session = None;
                state.binding.generation += 1;
            }
            let binding = (changed || switched).then(|| state.binding.bind(process, reader.id()));
            let ready = reader.id().is_some()
                || (reader.candidates.is_empty() && state.binding.last_session.is_none());
            let live = state.live.as_mut().unwrap();
            live.ready = ready;
            let thread_started = log.thread_started();
            let startup_changed = live.codex_thread_started != thread_started;
            live.codex_thread_started = thread_started;
            let settings = log.settings(&reader.settings);
            let settings_changed = settings != live.codex_settings;
            live.codex_settings = settings;
            live.update_reply(reader.id(), reader.last_reply.as_ref(), pending);
            live.question_cursor = reader.question_cursor();
            let rebound = binding
                .as_ref()
                .is_some_and(|binding| *binding != live.chat.binding);
            let turn_changed = live.update_turn(reader.preview(), rebound, &reader.messages);
            let revision = content_seq.load(std::sync::atomic::Ordering::Acquire);
            let refresh_preview = (live.preview == TurnPreview::PlainReply
                || !reader.questions.is_empty())
                && revision != projected_revision;
            projected_revision = revision;
            live.daemon_cursor = if daemon_bound { log.cursor() } else { None };
            if live.candidates != reader.candidates {
                live.candidates.clone_from(&reader.candidates);
            }
            if let Some(binding) = binding {
                live.chat.binding = binding;
                live.chat.messages.clone_from(&reader.messages);
                if live.questions != reader.questions {
                    live.questions.clone_from(&reader.questions);
                    live.question_page.current = None;
                }
            }
            let registration = indexed.source(&live.chat.binding, reader.selected_source());
            if changed
                || switched
                || refresh_preview
                || turn_changed
                || settings_changed
                || startup_changed
            {
                state.revision += 1;
                dirty.request_generic();
                wake.notify_one();
            }
            registration
        };
        indexed
            .save(ChatProvider::Codex, source, reader.cwd.as_deref())
            .await;
        tokio::time::sleep(if pending {
            Duration::from_millis(25)
        } else {
            Duration::from_millis(850)
        })
        .await;
    }
}

pub(crate) fn foreground_chat(shell: u32) -> Option<(ChatProvider, u32)> {
    let job = crate::detect::foreground_job(shell)?;
    let (agent, _, pid) = crate::detect::identify_agent_process_in_job(&job)?;
    match agent {
        Agent::Codex => Some((ChatProvider::Codex, pid)),
        Agent::Claude => Some((ChatProvider::Claude, pid)),
        Agent::Antigravity
            if job.processes.iter().any(|process| {
                process.pid == pid && crate::detect::is_interactive_antigravity_process(process)
            }) =>
        {
            Some((ChatProvider::Antigravity, pid))
        }
        _ => None,
    }
}

fn explicit_resume(shell: u32, pid: u32) -> Option<String> {
    let job = crate::detect::foreground_job(shell)?;
    let argv = job.processes.into_iter().find(|p| p.pid == pid)?.argv?;
    let mut args = argv.iter().skip(1).map(String::as_str).peekable();
    if args.peek().is_some_and(|arg| {
        std::path::Path::new(arg)
            .file_name()
            .is_some_and(|name| name == "codex.js")
    }) {
        args.next();
    }
    resume::thread_id(args).map(str::to_owned)
}

fn owned_files(shell: u32, process: Process) -> Vec<PathBuf> {
    let group = crate::detect::foreground_process_group_id(shell);
    if group.is_none()
        || crate::platform::live_pane_process_group(shell, process.pid, process.started) != group
    {
        return Vec::new();
    }
    let direct = files::open_files(process.pid);
    if !direct.is_empty() {
        return direct;
    }
    let Some(job) =
        crate::detect::foreground_job(shell).filter(|j| Some(j.process_group_id) == group)
    else {
        return Vec::new();
    };
    // npm shims and the native binary may share the foreground process group.
    // Inspect only Codex members, never files opened by an unrelated sibling.
    let mut paths = Vec::new();
    for member in job.processes {
        let pid = member.pid;
        if pid == process.pid {
            continue;
        }
        let single = crate::platform::ForegroundJob {
            process_group_id: pid,
            processes: vec![member],
        };
        if crate::detect::identify_agent_in_job(&single)
            .is_some_and(|(agent, _)| agent == Agent::Codex)
        {
            paths.extend(files::open_files(pid));
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_live() -> Live {
        let job = tokio::spawn(std::future::pending::<()>());
        Live {
            codex_settings: Default::default(),
            codex_thread_started: false,
            session_id: None,
            last_reply: None,
            process: Process { pid: 1, started: 1 },
            chat: CodexChat {
                control: None,
                thinking: false,
                supports_image_input: true,
                supports_file_input: true,
                provider: ChatProvider::Codex,
                binding: "current".into(),
                messages: Vec::new(),
                question: None,
            },
            candidates: Vec::new(),
            preview: TurnPreview::Inactive,
            submitted_at: None,
            ready: true,
            daemon_cursor: None,
            claude_source: None,
            agy_source: None,
            questions: Vec::new(),
            question_page: QuestionPage::default(),
            question_cursor: None,
            work: job.abort_handle(),
        }
    }

    #[tokio::test]
    async fn claude_question_is_exposed_once_native_keyboard_accepts_input() {
        let monitor = Monitor::default();
        let mut live = test_live();
        live.chat.provider = ChatProvider::Claude;
        let question = ChatQuestion {
            id: "tool:0".into(),
            ..Default::default()
        };
        live.questions.push(question.clone());
        monitor.0.lock().unwrap().live = Some(live);
        assert!(monitor
            .present_question("current", question.clone())
            .is_none());
        {
            let mut state = monitor.0.lock().unwrap();
            let page = &mut state.live.as_mut().unwrap().question_page;
            let deadline = page.claude_input_ready_at.unwrap();
            assert!(!page.claude_keyboard_ready(deadline - Duration::from_millis(1)));
            assert!(page.claude_keyboard_ready(deadline));
            assert!(!page.claude_keyboard_ready(deadline));
        }
        let projected = monitor
            .present_question("current", question.clone())
            .unwrap();
        assert_eq!(
            monitor.present_question("current", question).unwrap().id,
            projected.id
        );
    }

    #[tokio::test]
    async fn chat_thinking_bridges_submission_until_the_bound_turn_changes() {
        let monitor = Monitor::default();
        monitor.0.lock().unwrap().live = Some(test_live());
        monitor.submitted("previous");
        assert!(!monitor.snapshot().unwrap().0.thinking);
        monitor.submitted("current");
        let mut state = monitor.0.lock().unwrap();
        let live = state.live.as_mut().unwrap();
        assert!(live.chat.thinking);
        // A registry or file-path change may precede the first user record.
        assert!(!live.update_turn(TurnPreview::Inactive, false, &[]));
        assert!(live.chat.thinking);
        assert!(!live.update_turn(TurnPreview::StatusOnly, false, &[]));
        assert!(live.submitted_at.is_none());
        assert!(live.update_turn(TurnPreview::Inactive, false, &[]));
        assert!(!live.chat.thinking);

        live.submitted_at = Some(Instant::now() - Duration::from_secs(6));
        live.chat.thinking = true;
        assert!(live.update_turn(TurnPreview::Inactive, false, &[]));
        assert!(!live.chat.thinking);
    }

    #[tokio::test]
    async fn codex_question_reservation_rejects_duplicates_revisits_and_stale_rollouts() {
        let monitor = Monitor::default();
        let record = tempfile::NamedTempFile::new().unwrap();
        let questions: Vec<_> = (0..2)
            .map(|index| ChatQuestion {
                id: format!("call:{index}"),
                header: String::new(),
                question: "Same title".into(),
                options: Vec::new(),
                ..Default::default()
            })
            .collect();
        let mut live = test_live();
        live.questions = questions.clone();
        live.question_cursor = Some((record.path().to_owned(), 0));
        monitor.0.lock().unwrap().live = Some(live);

        let present = |index: usize| {
            monitor
                .present_question("current", questions[index].clone())
                .unwrap()
                .id
        };
        let submit = |id: &str| monitor.set_question_submitted("current", id, true);
        let first = present(0);
        assert!(!monitor.set_question_submitted("old binding", &first, true));
        assert!(submit(&first));
        assert_eq!(first, present(0));
        assert!(!submit(&first));
        let second = present(1);
        assert!(!submit(&first));
        let revisited = present(0);
        assert_ne!(revisited, first);
        assert!(!submit(&first));
        assert!(!submit(&second));
        assert!(submit(&revisited));
        // An unavailable PTY queue releases only the matching presentation.
        assert!(monitor.set_question_submitted("current", &revisited, false));
        assert!(submit(&revisited));
        let second = present(1);
        record.as_file().set_len(1).unwrap();
        assert!(!submit(&second));
    }

    #[test]
    fn first_rollout_preserves_composer_and_later_thread_changes_invalidate_it() {
        let mut state = SessionBinding::default();
        let cli = Process {
            pid: 42,
            started: 98,
        };
        let first = state.bind(cli, None);
        assert_eq!(state.bind(cli, Some("a")), first);
        assert_eq!(state.bind(cli, None), first);
        let second = state.bind(cli, Some("b"));
        assert_ne!(second, first);
        assert_eq!(state.bind(cli, None), second);
        assert_ne!(state.bind(cli, Some("a")), first);
        assert_ne!(
            state.bind(
                Process {
                    pid: 42,
                    started: 100
                },
                Some("b")
            ),
            second
        );
    }
}
