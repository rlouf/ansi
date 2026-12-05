//! What enters the actor from outside its lanes: a reload of the served
//! revision, the schedule tick, external events routed to agents, and the
//! drafts and traces a running agent sends back to be journaled.

use super::*;

pub(in crate::runtime) fn reload_actor(
    state: &mut ActorState,
    revision: ProjectRevision,
) -> Result<(), RuntimeError> {
    let routes = revision.routes()?;
    let scheduler = Scheduler::from_agents(revision.agents())?;
    state.project.archive.record(&revision)?;
    state.project.revision = revision;
    state.project.routes = routes;
    state.project.scheduler = scheduler;
    state.project.next_schedule_tick_ms = current_time_ms()?;
    Ok(())
}

pub(in crate::runtime) fn tick_schedules(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    now_ms: i64,
) -> Result<usize, RuntimeError> {
    if state.lanes.background == 0 {
        state.project.next_schedule_tick_ms = now_ms.saturating_add(SCHEDULE_TICK_INTERVAL_MS);
        return Ok(0);
    }
    let mut ids = UuidIdSource::new("scheduler");
    let requested = state.project.scheduler.tick(dispatch, now_ms, &mut ids)?;
    route_unrouted(dispatch, &state.project.routes)?;
    state.project.next_schedule_tick_ms = now_ms.saturating_add(SCHEDULE_TICK_INTERVAL_MS);
    Ok(requested.len())
}

pub(in crate::runtime) fn ingest_and_route(
    dispatch: &mut Dispatch,
    routes: &[Route],
    draft: DraftEvent,
) -> Result<IngressResult, RuntimeError> {
    let event = Event::from_draft(&next_event_id("evt"), current_time_ms()?, draft);
    let outcome = dispatch.ingest_event(event)?;
    if outcome.event.event_type.starts_with("ansi.") {
        let _resumed = resume_waits_for_event_id(dispatch, &outcome.event.id)?;
    }
    let _routed = route_unrouted(dispatch, routes)?;
    let route_count = dispatch.count_routed_queue_items_for_event(&outcome.event.id)?;
    Ok(IngressResult {
        event_id: outcome.event.id,
        cursor: outcome.event.cursor,
        inserted: outcome.inserted,
        route_count,
    })
}

pub(in crate::runtime) fn record_agent_draft(
    dispatch: &mut Dispatch,
    event_id: &str,
    draft: DraftEvent,
) -> Result<String, String> {
    let timestamp_ms = current_time_ms().map_err(|error| error.to_string())?;
    let event = Event::from_draft(event_id, timestamp_ms, draft);
    let outcome =
        crate::append_session_event(dispatch, event).map_err(|error| error.to_string())?;
    Ok(outcome.event.id)
}

pub(in crate::runtime) fn record_agent_trace(
    dispatch: &mut Dispatch,
    trace: &ansi_agent::TraceBatch,
) -> Result<(), String> {
    let objects = trace
        .objects
        .iter()
        .map(|value| (value.id.as_str(), &value.object))
        .collect::<Vec<_>>();
    let derivations = trace
        .derivations
        .iter()
        .map(|value| (value.id.as_str(), &value.derivation))
        .collect::<Vec<_>>();
    dispatch
        .persist_trace(&objects, &derivations)
        .map_err(|error| error.to_string())
}
