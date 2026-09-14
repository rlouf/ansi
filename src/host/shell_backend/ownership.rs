//! Owns host admission and handoff transitions independently of transport and Bash.

use std::io;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use ansi_executor::AbortSignal;

const LEASE_DURATION: Duration = Duration::from_secs(15);

/// Identifies one generation of shell authority.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Generation(u64);

impl Generation {
    /// Returns the existing wire representation.
    pub(super) fn wire(self) -> u64 {
        self.0
    }

    fn next(self) -> io::Result<Self> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or_else(|| io::Error::other("shell generation exhausted"))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FrontendId(String);

/// Identifies the frontend and generation authorized for a handoff.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Lease {
    frontend: FrontendId,
    generation: Generation,
}

impl Lease {
    /// Returns the generation enforced by the guest.
    pub(super) fn generation(&self) -> Generation {
        self.generation
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Attaching,
    Attached,
    Detaching,
}

#[derive(Debug, Eq, PartialEq)]
enum Owner {
    Executor,
    Frontend {
        lease: Lease,
        phase: Phase,
        expires: Instant,
    },
    Unowned,
}

/// Describes a handoff event after its corresponding process or transport effect.
#[derive(Clone, Copy, Debug)]
pub(super) enum Event {
    Renew,
    Attached,
    RequestDetach,
    Detached,
    Disconnected,
}

#[derive(Debug, Eq, PartialEq)]
struct State {
    generation: Generation,
    owner: Owner,
}

impl State {
    fn new() -> Self {
        Self {
            generation: Generation(0),
            owner: Owner::Executor,
        }
    }

    fn expire(&mut self, now: Instant) {
        if let Owner::Frontend { expires, .. } = &self.owner
            && now >= *expires
        {
            self.owner = Owner::Unowned;
        }
    }

    fn claim(&mut self, frontend: FrontendId, now: Instant) -> io::Result<Lease> {
        self.expire(now);
        if let Owner::Frontend { lease, .. } = &self.owner {
            return Err(io::Error::other(format!(
                "shell is controlled by {}",
                lease.frontend.0
            )));
        }
        let generation = self.generation.next()?;
        let lease = Lease {
            frontend,
            generation,
        };
        self.generation = generation;
        self.owner = Owner::Frontend {
            lease: lease.clone(),
            phase: Phase::Attaching,
            expires: now + LEASE_DURATION,
        };
        Ok(lease)
    }

    fn transition(&mut self, token: &Lease, event: Event, now: Instant) -> io::Result<()> {
        self.expire(now);
        let Owner::Frontend {
            lease,
            phase,
            expires,
        } = &mut self.owner
        else {
            return Err(io::Error::other("stale shell ownership generation"));
        };
        if lease != token {
            return Err(io::Error::other("stale shell ownership generation"));
        }
        match event {
            Event::Renew => *expires = now + LEASE_DURATION,
            Event::Attached => {
                if *phase != Phase::Attaching {
                    return Err(io::Error::other("shell handoff is not awaiting attachment"));
                }
                *phase = Phase::Attached;
                *expires = now + LEASE_DURATION;
            }
            Event::RequestDetach => {
                if *phase == Phase::Attaching {
                    return Err(io::Error::other("shell attachment has not completed"));
                }
                *phase = Phase::Detaching;
            }
            Event::Detached => {
                if *phase != Phase::Detaching {
                    return Err(io::Error::other("shell handoff is not awaiting detachment"));
                }
                let generation = self.generation.next()?;
                self.owner = Owner::Executor;
                self.generation = generation;
            }
            Event::Disconnected => {
                let generation = self.generation.next()?;
                self.owner = Owner::Unowned;
                self.generation = generation;
            }
        }
        Ok(())
    }

    fn executor(&self) -> Option<Generation> {
        match self.owner {
            Owner::Executor => Some(self.generation),
            Owner::Frontend { .. } | Owner::Unowned => None,
        }
    }
}

/// Synchronizes admission while keeping transition policy free of I/O and waits.
pub(super) struct Ownership {
    state: Mutex<State>,
    changed: Condvar,
}

impl Ownership {
    /// Creates initial executor authority for a shell binding.
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(State::new()),
            changed: Condvar::new(),
        }
    }

    /// Reserves terminal ownership before waiting for the current command.
    pub(super) fn claim(&self, frontend: &str) -> io::Result<Lease> {
        let mut state = self.state.lock().map_err(super::super::services::poison)?;
        let result = state.claim(FrontendId(frontend.into()), Instant::now());
        self.changed.notify_all();
        result
    }

    /// Applies an event only to the current lease.
    pub(super) fn transition(&self, lease: &Lease, event: Event) -> io::Result<()> {
        let mut state = self.state.lock().map_err(super::super::services::poison)?;
        let result = state.transition(lease, event, Instant::now());
        self.changed.notify_all();
        result
    }

    /// Waits for executor authority without holding the shell execution lock.
    pub(super) fn executor(&self, abort: &dyn AbortSignal) -> io::Result<Generation> {
        let mut state = self.state.lock().map_err(super::super::services::poison)?;
        loop {
            if abort.reason().is_some() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            state.expire(Instant::now());
            if let Some(generation) = state.executor() {
                return Ok(generation);
            }
            (state, _) = self
                .changed
                .wait_timeout(state, Duration::from_millis(25))
                .map_err(super::super::services::poison)?;
        }
    }

    /// Rechecks admission after acquiring the shell execution lock.
    pub(super) fn validate_executor(&self, generation: Generation) -> io::Result<bool> {
        let state = self.state.lock().map_err(super::super::services::poison)?;
        Ok(state.executor() == Some(generation))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(state: &mut State, name: &str, now: Instant) -> Lease {
        state.claim(FrontendId(name.into()), now).unwrap()
    }

    #[test]
    fn reservation_fences_executor_before_attachment_and_competing_claims() {
        let now = Instant::now();
        let mut state = State::new();
        let generation = state.executor().unwrap();
        let lease = claim(&mut state, "one", now);
        assert_ne!(lease.generation(), generation);
        assert_eq!(state.executor(), None);
        assert!(state.claim(FrontendId("two".into()), now).is_err());
        assert!(state.transition(&lease, Event::Detached, now).is_err());
        assert!(state.transition(&lease, Event::RequestDetach, now).is_err());
        state.transition(&lease, Event::Attached, now).unwrap();
        assert_eq!(state.executor(), None);
    }

    #[test]
    fn only_acknowledged_detach_returns_executor_authority() {
        let now = Instant::now();
        let mut state = State::new();
        let lease = claim(&mut state, "one", now);
        state.transition(&lease, Event::Attached, now).unwrap();
        assert!(state.transition(&lease, Event::Detached, now).is_err());
        for _attempt in 0..3 {
            state.transition(&lease, Event::RequestDetach, now).unwrap();
            state.transition(&lease, Event::Renew, now).unwrap();
            assert_eq!(state.executor(), None);
        }
        state.transition(&lease, Event::Detached, now).unwrap();
        assert_eq!(state.executor(), Some(lease.generation().next().unwrap()));
        assert!(state.transition(&lease, Event::Disconnected, now).is_err());
        assert!(state.executor().is_some());
    }

    #[test]
    fn disconnect_or_failed_effect_never_resumes_at_any_handoff_phase() {
        let now = Instant::now();
        for phase in [Phase::Attaching, Phase::Attached, Phase::Detaching] {
            let mut state = State::new();
            let lease = claim(&mut state, "one", now);
            match phase {
                Phase::Attaching => {}
                Phase::Attached => state.transition(&lease, Event::Attached, now).unwrap(),
                Phase::Detaching => {
                    state.transition(&lease, Event::Attached, now).unwrap();
                    state.transition(&lease, Event::RequestDetach, now).unwrap();
                }
            }
            state.transition(&lease, Event::Disconnected, now).unwrap();
            assert_eq!(state.executor(), None);
            let next = claim(&mut state, "two", now);
            for event in [
                Event::Renew,
                Event::Attached,
                Event::Detached,
                Event::Disconnected,
            ] {
                assert!(state.transition(&lease, event, now).is_err());
            }
            state.transition(&next, Event::Attached, now).unwrap();
        }
    }

    #[test]
    fn expiry_is_deterministic_and_cannot_be_revived_by_late_acknowledgements() {
        let now = Instant::now();
        for phase in [Phase::Attaching, Phase::Attached, Phase::Detaching] {
            let mut state = State::new();
            let lease = claim(&mut state, "one", now);
            match phase {
                Phase::Attaching => {}
                Phase::Attached => state.transition(&lease, Event::Attached, now).unwrap(),
                Phase::Detaching => {
                    state.transition(&lease, Event::Attached, now).unwrap();
                    state.transition(&lease, Event::RequestDetach, now).unwrap();
                }
            }
            let expired = now + LEASE_DURATION;
            assert!(state.transition(&lease, Event::Renew, expired).is_err());
            assert!(state.transition(&lease, Event::Detached, expired).is_err());
            assert_eq!(state.executor(), None);
            let next = claim(&mut state, "one", expired);
            assert_ne!(lease.generation(), next.generation());
            assert!(state.transition(&lease, Event::Attached, expired).is_err());
            state.transition(&next, Event::Attached, expired).unwrap();
        }
    }

    #[test]
    fn renewal_extends_only_the_current_lease() {
        let now = Instant::now();
        let mut state = State::new();
        let lease = claim(&mut state, "one", now);
        let later = now + Duration::from_secs(10);
        state.transition(&lease, Event::Renew, later).unwrap();
        state.expire(now + LEASE_DURATION);
        assert!(
            state
                .claim(FrontendId("two".into()), now + LEASE_DURATION)
                .is_err()
        );
        state.expire(later + LEASE_DURATION);
        assert_eq!(state.owner, Owner::Unowned);
    }
}
