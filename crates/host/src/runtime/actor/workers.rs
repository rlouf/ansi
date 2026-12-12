//! Only the actor owns worker threads. A claim token, never a session
//! name, identifies the worker entitled to release a slot.
use super::*;
use ansi_agent::SteerMessage;

#[derive(Default)]
pub(in crate::runtime) struct Workers {
    active: BTreeMap<String, ActiveAgent>,
    inboxes: BTreeMap<String, Vec<SteerMessage>>,
}

impl Workers {
    pub(super) fn register(&mut self, agent: ActiveAgent) {
        let token = agent.claim.token().as_str().to_owned();
        assert!(
            self.active.insert(token, agent).is_none(),
            "claim token reused"
        );
    }

    pub(super) fn owns(&self, claim: &QueueClaim) -> bool {
        self.active.contains_key(claim.token().as_str())
    }

    pub(super) fn finish(&mut self, claim: &QueueClaim) -> Option<ActiveAgent> {
        let agent = self.active.remove(claim.token().as_str())?;
        self.inboxes.remove(&agent.session);
        Some(agent)
    }

    pub(in crate::runtime) fn session(&self, id: &str) -> Option<&ActiveAgent> {
        self.active.values().find(|agent| agent.session == id)
    }

    pub(super) fn count(&self, lane: QueueLane) -> usize {
        match lane {
            QueueLane::Any => self.active.len(),
            _ => self.active.values().filter(|a| a.lane == lane).count(),
        }
    }

    pub(super) fn delegated(&self) -> impl Iterator<Item = &ActiveAgent> {
        self.active
            .values()
            .filter(|a| a.lane == QueueLane::Delegated)
    }

    pub(super) fn next_heartbeat(&self) -> Option<i64> {
        self.active.values().map(|a| a.heartbeat_at_ms).min()
    }

    pub(super) fn due(&mut self, now: i64) -> impl Iterator<Item = &mut ActiveAgent> {
        self.active
            .values_mut()
            .filter(move |a| a.heartbeat_at_ms <= now)
    }

    pub(in crate::runtime) fn cancel(&self, selected: impl Fn(&ActiveAgent) -> bool) {
        for agent in self.active.values().filter(|a| selected(a)) {
            let _cancelled = agent
                .cancellation
                .cancel(ansi_agent::AbortReason::Cancelled);
        }
    }

    pub(super) fn steer(&mut self, id: String, message: SteerMessage) -> bool {
        if self.session(&id).is_none() {
            return false;
        }
        self.inboxes.entry(id).or_default().push(message);
        true
    }

    pub(super) fn drain(&mut self, id: &str) -> Vec<SteerMessage> {
        self.inboxes.remove(id).unwrap_or_default()
    }
}
