//! Fences execution independently of a frontend's connection lifetime.

use std::io;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use ansi_executor::AbortSignal;

#[derive(Clone, Debug, Eq, PartialEq)]
enum Owner {
    Executor,
    Frontend(String),
    Unowned,
}

struct State {
    generation: u64,
    owner: Owner,
    expires: Option<Instant>,
}

pub(super) struct Ownership {
    state: Mutex<State>,
    changed: Condvar,
}

impl Ownership {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                generation: 0,
                owner: Owner::Executor,
                expires: None,
            }),
            changed: Condvar::new(),
        }
    }

    pub(super) fn claim(&self, frontend: &str) -> io::Result<u64> {
        let mut state = self.state.lock().map_err(super::super::services::poison)?;
        Self::expire(&mut state);
        if let Owner::Frontend(owner) = &state.owner {
            return Err(io::Error::other(format!("shell is controlled by {owner}")));
        }
        state.generation = state
            .generation
            .checked_add(1)
            .ok_or_else(|| io::Error::other("shell generation exhausted"))?;
        state.owner = Owner::Frontend(frontend.into());
        state.expires = Some(Instant::now() + Duration::from_secs(15));
        self.changed.notify_all();
        Ok(state.generation)
    }

    pub(super) fn renew(&self, frontend: &str, generation: u64) -> io::Result<()> {
        let mut state = self.state.lock().map_err(super::super::services::poison)?;
        Self::expire(&mut state);
        if state.generation != generation || state.owner != Owner::Frontend(frontend.into()) {
            return Err(io::Error::other("stale shell ownership generation"));
        }
        state.expires = Some(Instant::now() + Duration::from_secs(15));
        Ok(())
    }

    pub(super) fn release(&self, frontend: &str, generation: u64, resume: bool) -> io::Result<()> {
        let mut state = self.state.lock().map_err(super::super::services::poison)?;
        Self::expire(&mut state);
        if state.generation != generation || state.owner != Owner::Frontend(frontend.into()) {
            return Err(io::Error::other("stale shell ownership generation"));
        }
        state.generation = state
            .generation
            .checked_add(1)
            .ok_or_else(|| io::Error::other("shell generation exhausted"))?;
        state.owner = if resume {
            Owner::Executor
        } else {
            Owner::Unowned
        };
        state.expires = None;
        self.changed.notify_all();
        Ok(())
    }

    pub(super) fn executor(&self, abort: &dyn AbortSignal) -> io::Result<u64> {
        let mut state = self.state.lock().map_err(super::super::services::poison)?;
        loop {
            if abort.reason().is_some() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Self::expire(&mut state);
            if state.owner == Owner::Executor {
                return Ok(state.generation);
            }
            (state, _) = self
                .changed
                .wait_timeout(state, Duration::from_millis(25))
                .map_err(super::super::services::poison)?;
        }
    }

    pub(super) fn validate_executor(&self, generation: u64) -> io::Result<bool> {
        let state = self.state.lock().map_err(super::super::services::poison)?;
        Ok(state.owner == Owner::Executor && state.generation == generation)
    }

    fn expire(state: &mut State) {
        if state.expires.is_some_and(|expiry| Instant::now() >= expiry) {
            state.owner = Owner::Unowned;
            state.expires = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoffs_fence_old_commands_and_disconnect_never_resumes_execution() {
        let ownership = Ownership::new();
        assert!(ownership.validate_executor(0).unwrap());
        let first = ownership.claim("one").unwrap();
        assert!(!ownership.validate_executor(0).unwrap());
        assert!(ownership.claim("two").is_err());
        ownership.release("one", first, false).unwrap();
        assert!(!ownership.validate_executor(first + 1).unwrap());
        let second = ownership.claim("two").unwrap();
        assert!(ownership.renew("one", first).is_err());
        assert!(ownership.release("one", first, true).is_err());
        ownership.release("two", second, true).unwrap();
        assert!(ownership.validate_executor(second + 1).unwrap());
    }

    #[test]
    fn expired_owner_cannot_renew_or_release_a_new_lease() {
        let ownership = Ownership::new();
        let first = ownership.claim("one").unwrap();
        ownership.state.lock().unwrap().expires = Some(Instant::now());
        assert!(ownership.renew("one", first).is_err());
        assert!(!ownership.validate_executor(first).unwrap());
        let second = ownership.claim("two").unwrap();
        assert!(second > first);
        assert!(ownership.release("one", first, true).is_err());
        ownership.renew("two", second).unwrap();
    }
}
