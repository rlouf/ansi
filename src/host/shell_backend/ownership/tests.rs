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
