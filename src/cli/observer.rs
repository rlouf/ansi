//! Replays other frontends' journal events through the existing terminal renderer.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::host::projection::{Projection, recorded_output};
use crate::interpreter::InterpreterEvent;
use crate::ui::{HumanTurnPresenter, OutputStyle};
use ansi_dispatch::Dispatch;
use ansi_journal::EventFilter;

pub(super) struct Observer {
    dispatch: Dispatch,
    frontend: String,
    selected: Arc<Mutex<String>>,
    cursors: BTreeMap<String, u64>,
    last: Instant,
    next_turn: u64,
}

impl Observer {
    pub(super) fn new(
        database: &Path,
        frontend: &str,
        selected: Arc<Mutex<String>>,
    ) -> Result<Self, super::CliError> {
        Ok(Self {
            dispatch: Dispatch::open(database).map_err(super::session_backend_error)?,
            frontend: frontend.into(),
            selected,
            cursors: BTreeMap::new(),
            next_turn: 1,
            last: Instant::now() - Duration::from_secs(1),
        })
    }

    pub(super) fn poll(&mut self) -> (Vec<String>, u64) {
        if self.last.elapsed() < Duration::from_millis(100) {
            return (Vec::new(), self.next_turn);
        }
        self.last = Instant::now();
        let lines = match self.read() {
            Ok(lines) => lines,
            Err(error) => vec![format!("  observation error: {error}")],
        };
        (lines, self.next_turn)
    }

    fn read(&mut self) -> Result<Vec<String>, super::CliError> {
        let session = self
            .selected
            .lock()
            .map_err(|error| std::io::Error::other(error.to_string()))?
            .clone();
        let cursor = self.cursors.entry(session.clone()).or_default();
        let events = self
            .dispatch
            .list_events(&EventFilter {
                session_id: Some(session.clone()),
                after_cursor: Some(*cursor),
                limit: Some(256),
                ..Default::default()
            })
            .map_err(super::session_backend_error)?;
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let turns = Projection::new(&self.dispatch)
            .turns(&session)
            .map_err(super::session_backend_error)?;
        self.next_turn = turns.len() as u64 + 1;
        let mut own_queues = BTreeSet::new();
        let mut own_runs = BTreeSet::new();
        let mut numbers = BTreeMap::new();
        for (index, item) in turns.iter().enumerate() {
            numbers.insert(item.event_id().to_owned(), index + 1);
            let event = self
                .dispatch
                .get_event(item.event_id())
                .map_err(super::session_backend_error)?;
            if let Some(event) = event
                && event
                    .payload
                    .get("context")
                    .and_then(|context| context.get("frontend_id"))
                    .and_then(serde_json::Value::as_str)
                    == Some(self.frontend.as_str())
            {
                own_queues.insert(item.id().clone());
                if let Some(run) = event
                    .payload
                    .get("run_id")
                    .and_then(serde_json::Value::as_str)
                {
                    own_runs.insert(run.to_owned());
                }
            }
        }
        for attempt in self
            .dispatch
            .list_attempts()
            .map_err(super::session_backend_error)?
        {
            if own_queues.contains(attempt.queue_item_id())
                && let Some(run) = attempt.run_id()
            {
                own_runs.insert(run.as_str().to_owned());
            }
        }
        let mut lines = Vec::new();
        for event in events {
            *cursor = event.cursor.unwrap_or(*cursor);
            if event
                .run_id
                .as_ref()
                .is_some_and(|id| own_runs.contains(id))
            {
                continue;
            }
            if event.event_type == "session.message.requested" {
                if event
                    .payload
                    .get("context")
                    .and_then(|context| context.get("frontend_id"))
                    .and_then(serde_json::Value::as_str)
                    == Some(self.frontend.as_str())
                {
                    continue;
                }
                if let Some(text) = event
                    .payload
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                {
                    let turn = numbers.get(&event.id).copied().unwrap_or(1);
                    lines.push(format!("\n{turn} │ {text}\n"));
                }
            }
            let mut presenter =
                HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::detect(&std::io::stdout()));
            for output in recorded_output(&event) {
                presenter.render(&InterpreterEvent::from(output))?;
            }
            let bytes = presenter.into_inner()?;
            if !bytes.is_empty() {
                lines.push(
                    String::from_utf8_lossy(&bytes)
                        .trim_end_matches('\n')
                        .to_owned(),
                );
            }
        }
        Ok(lines)
    }
}
