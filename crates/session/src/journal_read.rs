use ansi_dispatch::{Attempt, Dispatch, DispatchError, QueueItem, QueueItemId, Session, SessionId};
use ansi_journal::{Event, EventFilter};
pub use ansi_protocol::{ObservationContext, ObservationWindow};
use ansi_substrate::{Derivation, Object};
/// The journal reads a frontend needs, independent of where the store lives.
pub trait JournalRead {
    /// Lists events matching `filter` in cursor order.
    fn list_events(&self, filter: &EventFilter) -> Result<Vec<Event>, DispatchError>;
    /// Returns candidates for child admission in journal order. A remote
    /// reader may include ordinary messages, which delegation_of ignores.
    fn delegation_candidates(&self) -> Result<Vec<Event>, DispatchError> {
        self.list_events(&EventFilter {
            event_type: Some(ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED.to_owned()),
            ..EventFilter::default()
        })
    }
    /// Returns one event by id.
    fn get_event(&self, event_id: &str) -> Result<Option<Event>, DispatchError>;
    /// Lists every queue item.
    fn list_queue_items(&self) -> Result<Vec<QueueItem>, DispatchError>;
    /// Lists one session's queue items in queue order; an unknown or
    /// malformed session has none.
    fn session_queue_items(&self, session: &str) -> Result<Vec<QueueItem>, DispatchError>;
    /// Returns one queue item by id.
    fn queue_item(&self, id: &QueueItemId) -> Result<Option<QueueItem>, DispatchError>;
    /// Lists every attempt.
    fn list_attempts(&self) -> Result<Vec<Attempt>, DispatchError>;
    /// Lists one queue item's attempts in attempt order.
    fn attempts_for(&self, id: &QueueItemId) -> Result<Vec<Attempt>, DispatchError> {
        let mut attempts: Vec<Attempt> = self
            .list_attempts()?
            .into_iter()
            .filter(|attempt| attempt.queue_item_id() == id)
            .collect();
        attempts.sort_by_key(Attempt::attempt_number);
        Ok(attempts)
    }
    /// Returns metadata for one observed page. None selects the individual reads
    /// used by clients attached to older runtimes.
    fn observation_context(
        &self,
        _window: &ObservationWindow,
    ) -> Result<Option<ObservationContext>, DispatchError> {
        Ok(None)
    }
    /// Optional batch read for the picker. Rows cover sessions with turns,
    /// ordered by ID. The caller supplies names and workspace paths.
    fn session_previews(
        &self,
    ) -> Result<Option<Vec<ansi_protocol::SessionIndexEntry>>, DispatchError> {
        Ok(None)
    }
    /// Lists session projections.
    fn list_sessions(&self) -> Result<Vec<Session>, DispatchError>;
    /// Returns one session projection.
    fn session_status(&self, session_id: &SessionId) -> Result<Session, DispatchError>;
    /// Returns one retained trace object by address.
    fn trace_object(&self, identifier: &str) -> Result<Option<Object>, DispatchError>;
    /// Returns all retained derivations whose `output_id` matches `output_id`.
    fn trace_derivations_for_output(
        &self,
        _output_id: &str,
    ) -> Result<Vec<Derivation>, DispatchError> {
        Ok(Vec::new())
    }
}

impl JournalRead for Dispatch {
    fn list_events(&self, filter: &EventFilter) -> Result<Vec<Event>, DispatchError> {
        Dispatch::list_events(self, filter)
    }

    fn delegation_candidates(&self) -> Result<Vec<Event>, DispatchError> {
        self.delegated_requests()
    }

    fn get_event(&self, event_id: &str) -> Result<Option<Event>, DispatchError> {
        Dispatch::get_event(self, event_id)
    }

    fn list_queue_items(&self) -> Result<Vec<QueueItem>, DispatchError> {
        Dispatch::list_queue_items(self)
    }

    fn session_queue_items(&self, session: &str) -> Result<Vec<QueueItem>, DispatchError> {
        let Ok(session) = session.parse::<SessionId>() else {
            return Ok(Vec::new());
        };
        Dispatch::list_session_queue_items(self, &session)
    }

    fn queue_item(&self, id: &QueueItemId) -> Result<Option<QueueItem>, DispatchError> {
        Dispatch::queue_item(self, id)
    }

    fn list_attempts(&self) -> Result<Vec<Attempt>, DispatchError> {
        Dispatch::list_attempts(self)
    }

    fn attempts_for(&self, id: &QueueItemId) -> Result<Vec<Attempt>, DispatchError> {
        Dispatch::list_attempts_for_queue_item(self, id)
    }

    fn observation_context(
        &self,
        window: &ObservationWindow,
    ) -> Result<Option<ObservationContext>, DispatchError> {
        Dispatch::observation_context(self, window).map(Some)
    }

    fn session_previews(
        &self,
    ) -> Result<Option<Vec<ansi_protocol::SessionIndexEntry>>, DispatchError> {
        self.list_session_previews().map(Some)
    }

    fn list_sessions(&self) -> Result<Vec<Session>, DispatchError> {
        Dispatch::list_sessions(self)
    }

    fn session_status(&self, session_id: &SessionId) -> Result<Session, DispatchError> {
        Dispatch::session_status(self, session_id)
    }

    fn trace_object(&self, identifier: &str) -> Result<Option<Object>, DispatchError> {
        Dispatch::trace_object(self, identifier)
    }

    fn trace_derivations_for_output(
        &self,
        output_id: &str,
    ) -> Result<Vec<Derivation>, DispatchError> {
        Dispatch::trace_derivations_for_output(self, output_id)
    }
}
