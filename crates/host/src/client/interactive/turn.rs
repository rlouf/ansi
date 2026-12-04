//! Following one submitted turn to its end: the progress it reports, the
//! activity shown while it runs, its children's counts, cancellation, and
//! the attempt it finished with; and the prompt a shell turn carries.

use super::*;

impl InteractiveHost {
    pub(super) fn follow_submitted(
        &mut self,
        submitted: crate::SubmittedTurn,
        mut source: crate::backend::ProgressSource,
        turn: u64,
        started: Instant,
        poll: &mut dyn FnMut() -> Result<(), InterpreterError>,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let shell = self.invocation.is_shell();
        let queue_item_id = submitted.queue_item_id.clone();
        if let Some(name) = self.pending_name.take()
            && let Err(InterpreterError::Session(error)) = self.rename(Some(&name))
        {
            emit(InterpreterEvent::Error(error.to_string()));
        }
        let mut streamed = false;
        let mut pending_text = String::new();
        let mut cancel_requested = false;
        let mut activity = ActivityTracker::new();
        let mut subagents = if shell {
            None
        } else {
            Some(self.backend.query(|journal| {
                super::subagents::Subagents::new(journal, &self.session, &submitted)
            })?)
        };
        let mut subagent_counts = ansi_interpreter::SubagentActivity::default();
        let mut subagent_refresh = Instant::now();
        activity.start(ActivityKind::Thinking { attempt: 1 }, emit);
        let attempt = loop {
            if self.disconnected.load(Ordering::SeqCst) {
                return Ok(InterpreterOutcome::Continue);
            }
            poll()?;
            if subagent_refresh.elapsed() >= std::time::Duration::from_secs(1) {
                if let Some(subagents) = &mut subagents {
                    let counts = self.backend.query(|journal| subagents.read(journal))?;
                    if counts != subagent_counts {
                        emit(InterpreterEvent::Subagents(counts));
                        subagent_counts = counts;
                    }
                }
                subagent_refresh = Instant::now();
            }
            if let Some(poll) = &mut self.question_poll {
                poll(&self.session)?;
            }
            if self.cancellation.load(Ordering::SeqCst) && !cancel_requested {
                cancel_requested = true;
                self.backend.cancel_turn(&submitted, &self.session)?;
            }
            // The phase is re-reported before anything can end it, so a phase
            // that lasted a second is shown to have, whenever it ended.
            activity.tick(emit);
            // Once the journal says the turn is over, the follower is drained
            // to the end of what the turn reported before the loop leaves.
            let finished = self.finished_turn(&queue_item_id)?;
            let progress = if finished.is_some() {
                self.backend.settle(&mut source, &submitted)
            } else {
                self.backend.poll_progress(&mut source, &submitted)
            };
            let mut reported = false;
            for update in progress {
                reported = true;
                match update {
                    TurnProgress::Observation(observation) => {
                        let completed_tool = match &observation {
                            Observation::ToolCallFinished {
                                name: _,
                                capability_id: _,
                                status: _,
                                result: _,
                            } => true,
                            Observation::TextDelta { text: _ } => {
                                streamed = true;
                                false
                            }
                            Observation::ToolCallStarted {
                                name: _,
                                capability_id: _,
                                input: _,
                            }
                            | Observation::ReasoningDelta { text: _ }
                            | Observation::Status { status: _, text: _ } => false,
                        };
                        if !completed_tool {
                            activity.observe(&observation, emit);
                        }
                        for event in progress_events(observation) {
                            emit_shell_progress(event, shell, &mut pending_text, emit);
                        }
                        if completed_tool {
                            activity.tool_finished(emit);
                        }
                    }
                    TurnProgress::Message(text) => {
                        streamed = true;
                        activity.finish(emit);
                        emit_shell_progress(
                            InterpreterEvent::AssistantText(text),
                            shell,
                            &mut pending_text,
                            emit,
                        );
                    }
                    TurnProgress::AttemptStarted { attempt } => {
                        if let Some(subagents) = &mut subagents {
                            self.backend
                                .query(|journal| subagents.refresh_runs(journal, &queue_item_id))?;
                        }
                        activity.attempt_started(attempt, emit);
                    }
                    TurnProgress::Failed(reason) => {
                        emit_shell_progress(
                            InterpreterEvent::Error(reason),
                            shell,
                            &mut pending_text,
                            emit,
                        );
                    }
                }
            }
            if reported {
                continue;
            }
            if let Some(attempt) = finished {
                let Some(attempt) = attempt else {
                    activity.finish(emit);
                    emit(InterpreterEvent::TurnFinished {
                        turn,
                        outcome: TurnOutcome::Cancelled,
                        steps: 0,
                        elapsed_millis: u64::try_from(started.elapsed().as_millis())
                            .unwrap_or(u64::MAX),
                    });
                    self.cancellation.store(false, Ordering::SeqCst);
                    return Ok(InterpreterOutcome::Continue);
                };
                break attempt;
            }
            std::thread::sleep(PROGRESS_POLL);
        };
        activity.finish(emit);
        let run_id = attempt
            .run_id()
            .map(|run| run.as_str().to_owned())
            .unwrap_or_default();
        let events = self.run_events(&run_id)?;
        if !streamed && !shell {
            for event in &events {
                if event.event_type != MODEL_CALL_EVENT {
                    continue;
                }
                let content = event
                    .payload
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !content.is_empty() {
                    emit(InterpreterEvent::AssistantText(content.to_owned()));
                }
            }
        }
        let mut outcome = match attempt.status() {
            AttemptStatus::Completed => TurnOutcome::Succeeded,
            AttemptStatus::Cancelled => TurnOutcome::Cancelled,
            AttemptStatus::Failed => {
                emit(InterpreterEvent::Error(
                    attempt.error().unwrap_or("the turn failed").to_owned(),
                ));
                TurnOutcome::Failed
            }
            AttemptStatus::Running => TurnOutcome::Failed,
        };
        if events
            .iter()
            .any(|event| event.event_type == crate::event_types::JOB_BLOCKED)
        {
            outcome = TurnOutcome::Blocked;
            emit(InterpreterEvent::Error(
                "a strict filter needs a decision; run it with a controlling terminal".to_owned(),
            ));
        }
        if events
            .iter()
            .any(|event| event.event_type == crate::event_types::JOB_INTERRUPTED)
        {
            outcome = TurnOutcome::Failed;
            emit(InterpreterEvent::Error(
                "the runtime stopped; effects may be incomplete and were not replayed".to_owned(),
            ));
        }
        // A turn that spent its step budget completed its attempt, but not
        // its work.
        if !shell
            && outcome == TurnOutcome::Succeeded
            && crate::projection::reached_model_call_limit(&events)
        {
            outcome = TurnOutcome::Failed;
            emit(InterpreterEvent::Error(
                crate::projection::MODEL_CALL_LIMIT.to_owned(),
            ));
        }
        if shell && outcome == TurnOutcome::Succeeded {
            let answer = crate::projection::completed_answer(&events).and_then(|answer| {
                answer.ok_or("The shell turn ended without a retained final answer.")
            });
            match answer {
                Ok(answer) => {
                    if !answer.is_empty() {
                        emit(InterpreterEvent::AssistantText(answer.to_owned()));
                    }
                }
                Err(error) => {
                    outcome = TurnOutcome::Failed;
                    emit(InterpreterEvent::Error(error.to_owned()));
                }
            }
        }
        let mut steps = 0;
        for event in &events {
            if event.event_type == MODEL_CALL_EVENT {
                steps += 1;
            }
        }
        if let Some(usage) = completed_turn_usage(&events) {
            emit(InterpreterEvent::TurnUsage(usage));
        }
        emit(InterpreterEvent::TurnFinished {
            turn,
            outcome,
            steps,
            elapsed_millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
        self.cancellation.store(false, Ordering::SeqCst);
        Ok(InterpreterOutcome::Continue)
    }

    /// Returns the turn's last attempt once its queue item is terminal. A
    /// failed attempt that dispatch will retry leaves the turn open.
    pub(super) fn finished_turn(
        &self,
        queue_item_id: &QueueItemId,
    ) -> Result<Option<Option<Attempt>>, InterpreterError> {
        let terminal = self
            .backend
            .query(|dispatch| dispatch.queue_item(queue_item_id))?
            .is_some_and(|item| {
                matches!(
                    item.status(),
                    QueueItemStatus::Completed
                        | QueueItemStatus::Cancelled
                        | QueueItemStatus::DeadLettered
                )
            });
        if !terminal {
            return Ok(None);
        }
        let attempts = self
            .backend
            .query(|dispatch| dispatch.attempts_for(queue_item_id))?;
        Ok(Some(
            attempts.into_iter().max_by_key(Attempt::attempt_number),
        ))
    }

    pub(super) fn run_events(&self, run_id: &str) -> Result<Vec<Event>, InterpreterError> {
        let run_id = run_id.to_owned();
        self.project(move |projection| projection.run_events(&run_id))
    }

    pub(super) fn shell_prompt(&mut self, instruction: String) -> Result<String, InterpreterError> {
        let mut observations = Vec::new();
        let mut omitted = 0;
        if self.invocation.is_shell() {
            let session = self.session.clone();
            let records = self.project(move |projection| {
                let mut after = 0;
                for event in projection.session_events(&session)? {
                    if timeline::user_message(&event).is_some() {
                        after = event.cursor.unwrap_or(after);
                    }
                }
                projection.shell_commands(&session, after)
            })?;
            let mut bytes = 0;
            for record in records.into_iter().rev() {
                if record.actor != "human" || record.completed_ms.is_none() {
                    continue;
                }
                let value = serde_json::to_value(&record)
                    .map_err(|error| session_error(error.to_string()))?;
                let size = value.to_string().len();
                if bytes + size > SHELL_OBSERVATION_LIMIT {
                    omitted += 1;
                    continue;
                }
                observations.push(value);
                bytes += size;
            }
            observations.reverse();
        }
        let input = self.input_evidence.take();
        if observations.is_empty() && input.is_none() && omitted == 0 {
            return Ok(instruction);
        }
        let mut message = String::from("{\"observations\":");
        message.push_str(
            &serde_json::to_string(&observations)
                .map_err(|error| session_error(error.to_string()))?,
        );
        message.push_str(&format!(",\"observations_omitted\":{omitted}"));
        message.push_str(",\"stdin\":");
        let input = input.map(|content| json!({"source": "stdin", "content": content}));
        message.push_str(
            &serde_json::to_string(&input).map_err(|error| session_error(error.to_string()))?,
        );
        message.push_str(",\"instruction\":");
        message.push_str(
            &serde_json::to_string(&instruction)
                .map_err(|error| session_error(error.to_string()))?,
        );
        message.push('}');
        Ok(message)
    }
}

fn completed_turn_usage(events: &[Event]) -> Option<ansi_interpreter::TurnUsage> {
    let completed = events
        .iter()
        .rev()
        .find(|event| event.event_type == ansi_dispatch::event_types::ATTEMPT_COMPLETED)?;
    let result = completed.payload.get("result")?;
    let usage = result.get("usage").and_then(Value::as_object)?;
    let input_tokens = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_tokens = usage
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    if input_tokens == 0 && output_tokens == 0 && total_tokens == 0 {
        return None;
    }
    let cached_tokens = usage
        .get("cached_tokens")
        .or_else(|| usage.get("cache_read_input_tokens"))
        .or_else(|| {
            usage
                .get("input_tokens_details")
                .and_then(|details| details.get("cached_tokens"))
        })
        .or_else(|| {
            usage
                .get("prompt_tokens_details")
                .and_then(|details| details.get("cached_tokens"))
        })
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let context_window_tokens = result
        .get("context_window_tokens")
        .or_else(|| usage.get("context_window_tokens"))
        .and_then(Value::as_u64)
        .filter(|tokens| *tokens > 0);
    Some(ansi_interpreter::TurnUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        cached_tokens,
        context_window_tokens,
    })
}
