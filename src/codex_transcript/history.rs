//! Replay the same provider projections as the live chat, retaining only page payloads.
use super::{antigravity, claude, rollout, ChatMessage, ChatProvider};
use crate::agent_history::{HistoryError, HistoryMessage, HistoryPage};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::ops::Range;
use std::path::{Path, PathBuf};

pub(super) struct Source {
    id: String,
    binding: String,
    path: PathBuf,
}

#[derive(Default)]
pub(super) struct Registration {
    saved: Option<Source>,
}

impl Registration {
    pub(super) fn source(&self, binding: &str, source: Option<(&str, &Path)>) -> Option<Source> {
        let (id, path) = source?;
        if self
            .saved
            .as_ref()
            .is_some_and(|s| s.id == id && s.binding == binding && s.path == path)
        {
            return None;
        }
        Some(Source {
            id: id.into(),
            binding: binding.into(),
            path: path.into(),
        })
    }

    pub(super) async fn save(
        &mut self,
        provider: ChatProvider,
        source: Option<Source>,
        cwd: Option<&Path>,
    ) {
        let Some(source) = source else {
            return;
        };
        let cwd = cwd.map(Path::to_owned);
        if let Ok(Ok(source)) = tokio::task::spawn_blocking(move || {
            crate::agent_history::remember(
                provider,
                &source.id,
                &source.binding,
                &source.path,
                cwd.as_deref(),
            )
            .map(|()| source)
        })
        .await
        {
            self.saved = Some(source);
        }
    }
}

struct Origin {
    id: String,
    discarded: bool,
}

/// Keep message identities across rewinds. Keep text and thumbnails only for the
/// requested page and the current row (the native adapter can still merge it).
pub(super) struct Capture {
    ids: Vec<Origin>,
    retained: VecDeque<usize>,
    limit: usize,
    before: Option<u64>,
    exact: Option<Range<usize>>,
    record: String,
    position: u64,
    slot: usize,
}

impl Capture {
    fn new(before: Option<u64>, limit: usize, exact: Option<Range<usize>>) -> Self {
        Self {
            ids: Vec::new(),
            retained: VecDeque::new(),
            limit,
            before,
            exact,
            record: String::new(),
            position: 0,
            slot: 0,
        }
    }

    fn discard(&mut self, messages: &mut [ChatMessage], index: usize) {
        messages[index].text = String::new();
        messages[index].images = Vec::new();
        self.ids[index].discarded = true;
    }

    pub(super) fn push(&mut self, messages: &mut Vec<ChatMessage>, message: ChatMessage) {
        // A rollback or a Claude branch switch truncates the native projection
        // before appending its replacement, including within the same record.
        let index = messages.len();
        self.ids.truncate(index);
        while self.retained.back().is_some_and(|&i| i >= index) {
            self.retained.pop_back();
        }
        if index > 0 && self.retained.back() != Some(&(index - 1)) {
            self.discard(messages, index - 1);
        }

        let keep = match &self.exact {
            Some(range) => range.contains(&index),
            None => self.before.is_none_or(|before| self.position <= before),
        };
        if keep {
            self.retained.push_back(index);
            // One extra row allows before to address any block of its origin record.
            if self.retained.len() > self.limit + 2 {
                let old = self.retained.pop_front().unwrap();
                self.discard(messages, old);
            }
        }
        let id = format!("h1.{:x}.{}.{:x}", self.position, self.record, self.slot);
        self.slot += 1;
        self.ids.push(Origin {
            id,
            discarded: false,
        });
        messages.push(message);
    }
}

enum Projection {
    Codex(rollout::Reader),
    Claude(claude::Conversation),
    Antigravity(antigravity::Conversation),
}

impl Projection {
    fn new(
        provider: ChatProvider,
        id: &str,
        path: &Path,
        cwd: Option<&Path>,
        capture: Capture,
    ) -> Self {
        match provider {
            ChatProvider::Codex => {
                let mut p = rollout::Reader::new(cwd.map(Path::to_owned));
                p.selected = Some((path.into(), id.into()));
                p.archive = Some(capture);
                Self::Codex(p)
            }
            ChatProvider::Claude => {
                let mut p = claude::Conversation::default();
                p.archive = Some(capture);
                Self::Claude(p)
            }
            ChatProvider::Antigravity => {
                let mut p = antigravity::Conversation::default();
                p.archive = Some(capture);
                Self::Antigravity(p)
            }
        }
    }

    fn capture(&mut self) -> &mut Capture {
        match self {
            Self::Codex(p) => p.archive.as_mut(),
            Self::Claude(p) => p.archive.as_mut(),
            Self::Antigravity(p) => p.archive.as_mut(),
        }
        .unwrap()
    }

    fn event(&mut self, id: &str, record: &Value, path: &Path, cwd: Option<&Path>) {
        match self {
            Self::Codex(p) => p.event(id, record),
            Self::Claude(p) => p.event_at(id, record, cwd),
            Self::Antigravity(p) => p.event(record, path.ancestors().nth(3).unwrap(), cwd),
        };
    }

    fn finish(self) -> (Vec<ChatMessage>, Vec<Origin>) {
        let (messages, capture) = match self {
            Self::Codex(p) => (p.messages, p.archive),
            Self::Claude(p) => (p.messages, p.archive),
            Self::Antigravity(p) => (p.messages, p.archive),
        };
        let mut ids = capture.unwrap().ids;
        ids.truncate(messages.len());
        (messages, ids)
    }
}

pub(crate) fn read(
    provider: ChatProvider,
    id: &str,
    path: &Path,
    cwd: Option<&Path>,
    before: Option<&str>,
    limit: usize,
) -> Result<HistoryPage, HistoryError> {
    let before_position = before
        .map(|cursor| {
            let parts = cursor.split('.').collect::<Vec<_>>();
            if parts.len() != 4 || parts[0] != "h1" || parts[2].len() != 32 {
                return Err(HistoryError::CursorExpired);
            }
            u64::from_str_radix(parts[1], 16).map_err(|_| HistoryError::CursorExpired)
        })
        .transpose()?;
    let mut file = File::open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
            HistoryError::HistoryUnavailable
        }
        _ => e.into(),
    })?;
    // Read a finite snapshot even while the CLI is appending.
    let size = file.metadata()?.len();
    let mut exact = None;
    loop {
        file.rewind()?;
        let mut source = BufReader::new((&mut file).take(size));
        let mut line = Vec::new();
        let mut position = 0;
        let mut prefix = Sha256::new();
        prefix.update(provider.key());
        prefix.update(id);
        let mut projection = Projection::new(
            provider,
            id,
            path,
            cwd,
            Capture::new(before_position, limit, exact.clone()),
        );
        loop {
            line.clear();
            let length = source.read_until(b'\n', &mut line)?;
            if length == 0 || !line.ends_with(b"\n") {
                break;
            }
            // Prefix identity survives appends and detects rewrites at a reused offset.
            prefix.update(&line);
            if let Ok(record) = serde_json::from_slice::<Value>(&line) {
                if provider == ChatProvider::Codex
                    && position == 0
                    && !rollout::user_header(&record, id)
                {
                    return Err(HistoryError::HistoryUnavailable);
                }
                let capture = projection.capture();
                capture.position = position;
                capture.record = format!("{:x}", prefix.clone().finalize())[..32].to_owned();
                capture.slot = 0;
                projection.event(id, &record, path, cwd);
            } else if provider == ChatProvider::Codex && position == 0 {
                return Err(HistoryError::HistoryUnavailable);
            }
            position += length as u64;
        }
        let (messages, ids) = projection.finish();
        let end = match before {
            None => ids.len(),
            Some(cursor) => ids
                .iter()
                .position(|origin| origin.id == cursor)
                .ok_or(HistoryError::CursorExpired)?,
        };
        let range = end.saturating_sub(limit)..end;
        // A deep rewind can reveal a row that fell outside the rolling page.
        // Replay that precise range against the same snapshot.
        if ids[range.clone()].iter().any(|o| o.discarded) {
            if exact.is_some() {
                return Err(HistoryError::CursorExpired);
            }
            exact = Some(range);
            continue;
        }
        let next_cursor =
            (range.start != 0 && !range.is_empty()).then(|| ids[range.start].id.clone());
        let messages = messages
            .into_iter()
            .zip(ids)
            .skip(range.start)
            .take(range.len())
            .map(|(msg, origin)| HistoryMessage::from_chat(origin.id, msg))
            .collect();
        return Ok(HistoryPage {
            provider: provider.key().into(),
            session_id: id.into(),
            messages,
            next_cursor,
        });
    }
}
