use std::time::Duration;

use super::{AgentSession, Error, Snapshot};

/// A pull-based subscription. Revisions belong to the observed pane and binding.
/// Polling can coalesce changes. A gap is followed by a full resynchronization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubscriptionEvent {
    Initial(Snapshot),
    Updated(Snapshot),
    Gap {
        previous_revision: u64,
        current_revision: u64,
    },
    Resynced(Snapshot),
}

pub struct Subscription {
    session: AgentSession,
    baseline: Snapshot,
    pending: Option<SubscriptionEvent>,
    interrupted: bool,
}

impl Subscription {
    pub(super) fn new(session: AgentSession) -> Result<Self, Error> {
        let initial = session.snapshot()?;
        Ok(Self {
            session,
            baseline: initial.clone(),
            pending: Some(SubscriptionEvent::Initial(initial)),
            interrupted: false,
        })
    }

    /// Returns immediately if a queued event is available. Otherwise performs
    /// one blocking local request and returns None when the snapshot is unchanged.
    pub fn poll(&mut self) -> Result<Option<SubscriptionEvent>, Error> {
        if let Some(event) = self.pending.take() {
            return Ok(Some(event));
        }
        let current = self
            .session
            .snapshot()
            .inspect_err(|_| self.interrupted = true)?;
        Ok(self.observe(current))
    }

    fn observe(&mut self, current: Snapshot) -> Option<SubscriptionEvent> {
        if current == self.baseline && !self.interrupted {
            return None;
        }
        let previous_revision = self.baseline.revision;
        let current_revision = current.revision;
        self.baseline = current.clone();
        if std::mem::take(&mut self.interrupted)
            || current_revision < previous_revision
            || current_revision.saturating_sub(previous_revision) > 1
        {
            self.pending = Some(SubscriptionEvent::Resynced(current));
            Some(SubscriptionEvent::Gap {
                previous_revision,
                current_revision,
            })
        } else {
            Some(SubscriptionEvent::Updated(current))
        }
    }

    /// Blocks until a change or error. Use poll on a worker for cancellable waits.
    pub fn next_event(&mut self) -> Result<SubscriptionEvent, Error> {
        loop {
            if let Some(event) = self.poll()? {
                return Ok(event);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}
