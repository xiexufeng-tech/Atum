//! A reader stays on a fixed transcript while scrolling. Returning to the bottom
//! releases its pages and resumes the live projection, including partial replies.
use std::sync::mpsc::{self, Receiver, TryRecvError};

use crate::agent_history::{self, HistoryError, HistoryPage};
use crate::codex_transcript::ChatMessage;

#[derive(Default)]
pub(super) struct History {
    page: Option<Vec<ChatMessage>>,
    before: Option<String>,
    pending: Option<Receiver<Result<HistoryPage, HistoryError>>>,
    pub(super) error: Option<String>,
}

impl History {
    pub(super) fn rows<'a>(&'a self, live: &'a [ChatMessage]) -> &'a [ChatMessage] {
        self.page.as_deref().unwrap_or(live)
    }

    pub(super) fn reading(&self) -> bool {
        self.page.is_some() || self.pending.is_some()
    }

    pub(super) fn earlier(&mut self, binding: &str) {
        if binding.is_empty()
            || self.pending.is_some()
            || self.page.is_some() && self.before.is_none()
        {
            return;
        }
        let binding = binding.to_owned();
        let before = self.before.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        match crate::thread_spawn::spawn_named("atum-chat-history", move || {
            let page = agent_history::for_binding(&binding).and_then(|source| {
                // The initial page spans the largest live window plus one older page.
                let size = if before.is_none() { 144 } else { 48 };
                agent_history::read(
                    &source.provider,
                    &source.session_id,
                    before.as_deref(),
                    size,
                )
            });
            let _ = tx.send(page);
        }) {
            Ok(_) => {
                self.pending = Some(rx);
                self.error = None;
            }
            Err(err) => self.error = Some(err.to_string()),
        }
    }

    pub(super) fn complete(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                self.error = Some("读取历史记录时连接中断。".into());
                return true;
            }
        };
        self.pending = None;
        match result {
            Ok(page) if !page.messages.is_empty() => {
                let mut rows: Vec<_> = page
                    .messages
                    .into_iter()
                    .map(|row| row.into_chat())
                    .collect();
                rows.append(self.page.get_or_insert_with(Vec::new));
                self.page = Some(rows);
                self.before = page.next_cursor;
            }
            Ok(_) => self.before = None,
            Err(HistoryError::CursorExpired) => {
                *self = Self::default();
                self.error = Some("历史记录已更新。向上滚动可重新读取。".into());
            }
            Err(_) => self.error = Some("暂时无法读取此会话的历史记录。".into()),
        }
        true
    }
}
