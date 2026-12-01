//! Read the visible conversation from the rollout owned by a pane's live Codex TUI.
mod daemon;
mod files;
mod resume;
mod rollout;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::detect::Agent;
use crate::render_signal::RenderSignal;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ChatRole {
    User,
    Assistant,
    Activity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatMessage {
    pub(crate) role: ChatRole,
    pub(crate) text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CodexChat {
    pub(crate) binding: String,
    pub(crate) messages: Vec<ChatMessage>,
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

struct Live {
    process: Process,
    chat: CodexChat,
    candidates: Vec<PathBuf>,
    preview: TurnPreview,
    ready: bool,
    daemon_cursor: Option<(PathBuf, u64)>,
    work: tokio::task::AbortHandle,
}

impl Drop for Live {
    fn drop(&mut self) {
        self.work.abort();
    }
}

#[derive(Default)]
struct State {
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
        pid: Option<u32>,
        dirty: &Arc<RenderSignal>,
        wake: &Arc<Notify>,
        content_seq: &Arc<std::sync::atomic::AtomicU64>,
    ) {
        let process = pid.and_then(Process::new);
        let mut state = self.0.lock().unwrap();
        if state.live.as_ref().map(|live| live.process) == process {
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
        if let Some(process) = process {
            let owner = Arc::downgrade(&self.0);
            let dirty = dirty.clone();
            let wake = wake.clone();
            let recording = state
                .recording
                .as_ref()
                .and_then(|dir| dir.path().canonicalize().ok());
            let work = tokio::spawn(follow(
                shell,
                process,
                owner,
                dirty,
                wake,
                recording,
                content_seq.clone(),
            ));
            let binding = state.binding.bind(process, None);
            state.live = Some(Live {
                process,
                candidates: Vec::new(),
                preview: TurnPreview::Inactive,
                ready: state.binding.last_session.is_none(),
                daemon_cursor: None,
                chat: CodexChat {
                    binding,
                    messages: Vec::new(),
                },
                work: work.abort_handle(),
            });
        }
        dirty.request_generic();
        wake.notify_one();
    }

    pub(crate) fn reported(&self, pid: u32, id: String, path: Option<PathBuf>) {
        if let Some(process) = Process::new(pid) {
            self.0.lock().unwrap().reported = Some((
                process,
                id.clone(),
                path.filter(|p| p.is_absolute() && rollout::rollout_id(p) == Some(id.as_str())),
            ));
        }
    }

    pub(crate) fn snapshot(&self) -> Option<(CodexChat, TurnPreview)> {
        self.0
            .lock()
            .unwrap()
            .live
            .as_ref()
            .map(|live| (live.chat.clone(), live.preview))
    }

    pub(crate) fn active(&self) -> bool {
        self.0.lock().unwrap().live.is_some()
    }

    pub(crate) fn matches(&self, binding: &str, shell: u32) -> bool {
        let Some(process) = foreground_pid(shell).and_then(Process::new) else {
            return false;
        };
        let state = self.0.lock().unwrap();
        let Some(live) = &state.live else {
            return false;
        };
        if !live.ready || live.process != process || live.chat.binding != binding {
            return false;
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
    let mut projected_revision = 0;
    let mut log = daemon::ClientLog::new(explicit_resume(shell, process.pid));
    let mut observed_switches = 0;
    let mut reader = rollout::Reader::default();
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
        {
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
            live.preview = reader.preview();
            let revision = content_seq.load(std::sync::atomic::Ordering::Acquire);
            let refresh_preview =
                live.preview == TurnPreview::PlainReply && revision != projected_revision;
            projected_revision = revision;
            live.daemon_cursor = if daemon_bound { log.cursor() } else { None };
            if live.candidates != reader.candidates {
                live.candidates.clone_from(&reader.candidates);
            }
            if let Some(binding) = binding {
                live.chat.binding = binding;
                live.chat.messages.clone_from(&reader.messages);
            }
            if changed || switched || refresh_preview {
                dirty.request_generic();
                wake.notify_one();
            }
        }
        tokio::time::sleep(if pending {
            Duration::from_millis(25)
        } else {
            Duration::from_millis(850)
        })
        .await;
    }
}

pub(crate) fn foreground_pid(shell: u32) -> Option<u32> {
    let job = crate::detect::foreground_job(shell)?;
    let (agent, _, pid) = crate::detect::identify_agent_process_in_job(&job)?;
    (agent == Agent::Codex).then_some(pid)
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
