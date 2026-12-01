//! Follows a turn's phases so the REPL can show what it waits on and for
//! how long.

use super::*;

/// Follows a turn's phases so the REPL can show what it is waiting on and
/// for how long. Both backends report the same boundaries, as observations
/// in this process or as committed events from a server.
pub(super) struct ActivityTracker {
    pub(super) active: Option<ActiveActivity>,
    pub(super) running_tools: usize,
    pub(super) attempt: usize,
}

pub(super) struct ActiveActivity {
    pub(super) kind: ActivityKind,
    pub(super) started: Instant,
    pub(super) reported_second: u64,
}

impl ActivityTracker {
    pub(super) fn new() -> Self {
        Self {
            active: None,
            running_tools: 0,
            attempt: 1,
        }
    }

    pub(super) fn start(&mut self, kind: ActivityKind, emit: &mut dyn FnMut(InterpreterEvent)) {
        self.finish(emit);
        self.active = Some(ActiveActivity {
            kind,
            started: Instant::now(),
            reported_second: 0,
        });
        emit(InterpreterEvent::Activity(InterpreterActivity {
            kind,
            elapsed_millis: 0,
        }));
    }

    pub(super) fn finish(&mut self, emit: &mut dyn FnMut(InterpreterEvent)) {
        let Some(active) = self.active.take() else {
            return;
        };
        emit(InterpreterEvent::ActivityFinished(InterpreterActivity {
            kind: active.kind,
            elapsed_millis: elapsed_millis(active.started),
        }));
    }

    /// Re-reports the active phase once per elapsed second.
    pub(super) fn tick(&mut self, emit: &mut dyn FnMut(InterpreterEvent)) {
        let Some(active) = &mut self.active else {
            return;
        };
        let elapsed = elapsed_millis(active.started);
        let second = elapsed / 1_000;
        if second <= active.reported_second {
            return;
        }
        active.reported_second = second;
        emit(InterpreterEvent::Activity(InterpreterActivity {
            kind: active.kind,
            elapsed_millis: elapsed,
        }));
    }

    pub(super) fn observe(
        &mut self,
        observation: &Observation,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) {
        match observation {
            Observation::TextDelta { text } if !text.is_empty() => self.finish(emit),
            Observation::ToolCallStarted {
                name: _,
                capability_id: _,
                input: _,
            } => self.tool_started(emit),
            Observation::ToolCallFinished {
                name: _,
                capability_id: _,
                status: _,
                result: _,
            } => self.tool_finished(emit),
            Observation::TextDelta { text: _ }
            | Observation::ReasoningDelta { text: _ }
            | Observation::Status { status: _, text: _ } => {}
        }
    }

    pub(super) fn attempt_started(
        &mut self,
        attempt: usize,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) {
        if attempt > self.attempt {
            self.attempt = attempt;
            self.running_tools = 0;
            self.start(ActivityKind::Thinking { attempt }, emit);
        }
    }

    pub(super) fn tool_started(&mut self, emit: &mut dyn FnMut(InterpreterEvent)) {
        self.running_tools = self.running_tools.saturating_add(1);
        if self.running_tools == 1 {
            self.start(ActivityKind::Running, emit);
        }
    }

    pub(super) fn tool_finished(&mut self, emit: &mut dyn FnMut(InterpreterEvent)) {
        self.running_tools = self.running_tools.saturating_sub(1);
        if self.running_tools == 0 {
            self.start(
                ActivityKind::Thinking {
                    attempt: self.attempt,
                },
                emit,
            );
        }
    }
}

/// Turns a live observation into the events the REPL renders.
pub(super) fn progress_events(observation: Observation) -> Vec<InterpreterEvent> {
    match observation {
        Observation::TextDelta { text } => vec![InterpreterEvent::AssistantDelta(text)],
        Observation::ReasoningDelta { text } if !text.is_empty() => {
            vec![InterpreterEvent::ReasoningDelta(text)]
        }
        Observation::ReasoningDelta { text: _ } => Vec::new(),
        Observation::Status { status: _, text } => vec![InterpreterEvent::Status(text)],
        Observation::ToolCallStarted {
            name,
            capability_id,
            input,
        } => vec![tool_started(capability_id.as_ref(), &name, &input)],
        Observation::ToolCallFinished {
            name,
            capability_id,
            status: _,
            result,
        } => tool_finished(capability_id.as_ref(), &name, &result),
    }
}

pub(super) fn elapsed_millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub(super) fn emit_shell_progress(
    event: InterpreterEvent,
    shell: bool,
    pending: &mut String,
    emit: &mut dyn FnMut(InterpreterEvent),
) {
    if !shell {
        emit(event);
        return;
    }
    match event {
        InterpreterEvent::AssistantDelta(text) => pending.push_str(&text),
        InterpreterEvent::AssistantText(text) => *pending = text,
        event @ (InterpreterEvent::ShellCommand(_) | InterpreterEvent::ActionStarted(_)) => {
            if !pending.is_empty() {
                emit(InterpreterEvent::AssistantText(std::mem::take(pending)));
            }
            emit(event);
        }
        event => emit(event),
    }
}
