//! Read-only journal access shared by local and attached frontends.
//!
//! A frontend that owns its runtime reads the journal through the runtime's
//! own dispatch connection. A frontend attached to a server never opens the
//! store: every read becomes an `ansi.journal.read` request, so the same
//! projections work over a forwarded socket on another machine. The server
//! answers those requests from [`JournalReaders`], a pool of read-only
//! connections that never waits behind the runtime actor's mailbox.

use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use ansi_dispatch::{Attempt, Dispatch, DispatchError, QueueItem, QueueItemId, Session, SessionId};
use ansi_journal::{Event, EventFilter};
use ansi_substrate::Object;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::remote::IpcClient;
use super::runtime::RuntimeError;

/// The journal reads a frontend needs, independent of where the store lives.
pub trait JournalRead {
    /// Lists events matching `filter` in cursor order.
    fn list_events(&self, filter: &EventFilter) -> Result<Vec<Event>, DispatchError>;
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
    /// Lists session projections.
    fn list_sessions(&self) -> Result<Vec<Session>, DispatchError>;
    /// Returns one session projection.
    fn session_status(&self, session_id: &SessionId) -> Result<Session, DispatchError>;
    /// Returns one retained trace object by address.
    fn trace_object(&self, identifier: &str) -> Result<Option<Object>, DispatchError>;
}

impl JournalRead for Dispatch {
    fn list_events(&self, filter: &EventFilter) -> Result<Vec<Event>, DispatchError> {
        Dispatch::list_events(self, filter)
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

    fn list_sessions(&self) -> Result<Vec<Session>, DispatchError> {
        Dispatch::list_sessions(self)
    }

    fn session_status(&self, session_id: &SessionId) -> Result<Session, DispatchError> {
        Dispatch::session_status(self, session_id)
    }

    fn trace_object(&self, identifier: &str) -> Result<Option<Object>, DispatchError> {
        Dispatch::trace_object(self, identifier)
    }
}

/// The ipc method that answers journal reads for attached frontends.
pub const JOURNAL_READ_METHOD: &str = "ansi.journal.read";

/// A read waiting for a free connection.
type ReadTask = Box<dyn FnOnce(&Dispatch) + Send>;

/// Read-only journal connections that answer independently of the runtime actor.
///
/// The actor owns the writing connection and serializes every mutation and
/// refresh behind one mailbox, so a read queued there waits for whatever
/// work precedes it. Reads for attached frontends run here instead, each on
/// its own read-only connection. The store's write-ahead log lets a read
/// proceed while the actor commits, and every read observes each event that
/// was committed before it began.
pub struct JournalReaders {
    children: mpsc::Sender<ReadTask>,
    workers: Vec<thread::JoinHandle<()>>,
}

impl JournalReaders {
    /// Opens `workers` read-only connections to the store at `database`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the store cannot be opened read-only or
    /// a reader thread cannot start.
    pub fn open(database: &Path, workers: usize) -> Result<Self, RuntimeError> {
        let (children, receiver) = mpsc::channel::<ReadTask>();
        let receiver = Arc::new(Mutex::new(receiver));
        let mut handles = Vec::new();
        for index in 0..workers.max(1) {
            let dispatch = Dispatch::open_read_only_waiting(database).map_err(|error| {
                RuntimeError::new(format!("cannot open a journal reader: {error}"))
            })?;
            let receiver = Arc::clone(&receiver);
            let handle = thread::Builder::new()
                .name(format!("ansi-journal-reader-{index}"))
                .spawn(move || {
                    loop {
                        let child = {
                            let Ok(receiver) = receiver.lock() else {
                                return;
                            };
                            receiver.recv()
                        };
                        let Ok(child) = child else {
                            return;
                        };
                        child(&dispatch);
                    }
                })
                .map_err(|error| {
                    RuntimeError::new(format!("cannot start a journal reader: {error}"))
                })?;
            handles.push(handle);
        }
        Ok(Self {
            children,
            workers: handles,
        })
    }

    /// Runs `read` on the next free connection and returns its result.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the readers have stopped.
    pub fn read<T>(
        &self,
        read: impl FnOnce(&Dispatch) -> T + Send + 'static,
    ) -> Result<T, RuntimeError>
    where
        T: Send + 'static,
    {
        let (reply, receiver) = mpsc::channel();
        let child: ReadTask = Box::new(move |dispatch: &Dispatch| {
            let _sent = reply.send(read(dispatch));
        });
        self.children
            .send(child)
            .map_err(|_error| RuntimeError::new("the journal readers have stopped"))?;
        receiver
            .recv()
            .map_err(|_error| RuntimeError::new("a journal reader stopped during a read"))
    }

    /// Returns how many connections answer reads.
    #[must_use]
    pub fn connections(&self) -> usize {
        self.workers.len()
    }
}

/// Reads the journal by asking the runtime, through its `ansi.journal.read`
/// method, whether that runtime lives in another process, on another
/// machine, or inside this process behind a local server.
///
/// Carries one named journal read to the runtime and brings its result
/// back: the namespace's `journal/read` file, or the ipc-v0 method while
/// that still exists.
pub trait JournalTransport {
    /// Answers `read` with `params`, as the read's result value.
    ///
    /// # Errors
    ///
    /// Returns the failure as text.
    fn read_journal(&self, read: &str, params: Map<String, Value>) -> Result<Value, String>;
}

impl<T: JournalTransport + ?Sized> JournalTransport for &T {
    fn read_journal(&self, read: &str, params: Map<String, Value>) -> Result<Value, String> {
        (**self).read_journal(read, params)
    }
}

impl JournalTransport for IpcClient {
    fn read_journal(&self, read: &str, params: Map<String, Value>) -> Result<Value, String> {
        let mut request = Map::new();
        request.insert("read".to_owned(), Value::String(read.to_owned()));
        request.insert("params".to_owned(), Value::Object(params));
        let response = self
            .request(JOURNAL_READ_METHOD, request)
            .map_err(|error| error.to_string())?;
        response
            .get("result")
            .cloned()
            .ok_or_else(|| "the server returned no result".to_owned())
    }
}

/// The transport may be borrowed, as the backend does while a turn runs, or
/// owned, as a background observer with its own connection does.
pub struct JournalClient<C> {
    client: C,
}

impl<C> JournalClient<C>
where
    C: JournalTransport,
{
    /// Reads through `client`.
    pub fn new(client: C) -> Self {
        Self { client }
    }

    fn read<T>(&self, read: &str, params: Map<String, Value>) -> Result<T, DispatchError>
    where
        T: DeserializeOwned,
    {
        let result = self
            .client
            .read_journal(read, params)
            .map_err(|error| transport(read, error))?;
        serde_json::from_value(result).map_err(|error| transport(read, error))
    }
}

fn transport(read: &str, error: impl std::fmt::Display) -> DispatchError {
    DispatchError::Transport {
        detail: format!("journal read {read} failed: {error}"),
    }
}

impl<C> JournalRead for JournalClient<C>
where
    C: JournalTransport,
{
    fn list_events(&self, filter: &EventFilter) -> Result<Vec<Event>, DispatchError> {
        let mut filter = filter.clone();
        let limit = filter.limit.unwrap_or(usize::MAX);
        let mut events = Vec::new();
        while events.len() < limit {
            filter.limit = Some((limit - events.len()).min(128));
            let page: EventPage =
                self.read("list_events_page", object(json!({"filter": filter})))?;
            let Some(last) = page.events.last() else {
                break;
            };
            let cursor = last
                .cursor
                .ok_or_else(|| transport("list_events", "an event has no cursor"))?;
            if filter.newest_first {
                filter.before_cursor = Some(cursor);
            } else {
                filter.after_cursor = Some(cursor);
                filter.before_cursor = page.before_cursor;
            }
            events.extend(page.events);
        }
        Ok(events)
    }

    fn get_event(&self, event_id: &str) -> Result<Option<Event>, DispatchError> {
        self.read("get_event", object(json!({"event_id": event_id})))
    }

    fn list_queue_items(&self) -> Result<Vec<QueueItem>, DispatchError> {
        self.read("list_queue_items", Map::new())
    }

    fn session_queue_items(&self, session: &str) -> Result<Vec<QueueItem>, DispatchError> {
        self.read(
            "session_queue_items",
            object(json!({"session_id": session})),
        )
    }

    fn queue_item(&self, id: &QueueItemId) -> Result<Option<QueueItem>, DispatchError> {
        self.read("queue_item", object(json!({"id": id.as_str()})))
    }

    fn list_attempts(&self) -> Result<Vec<Attempt>, DispatchError> {
        self.read("list_attempts", Map::new())
    }

    fn list_sessions(&self) -> Result<Vec<Session>, DispatchError> {
        self.read("list_sessions", Map::new())
    }

    fn session_status(&self, session_id: &SessionId) -> Result<Session, DispatchError> {
        self.read(
            "session_status",
            object(json!({"session_id": session_id.as_str()})),
        )
    }

    fn trace_object(&self, identifier: &str) -> Result<Option<Object>, DispatchError> {
        self.read("trace_object", object(json!({"identifier": identifier})))
    }
}

/// Answers one `ansi.journal.read` request against a dispatch connection.
///
/// # Errors
///
/// Returns [`DispatchError`] when the read itself fails; an unknown read name
/// or malformed parameters are reported as [`DispatchError::Transport`].
pub fn answer_journal_read(
    dispatch: &Dispatch,
    read: &str,
    params: &Map<String, Value>,
) -> Result<Value, DispatchError> {
    fn encode<T: serde::Serialize>(value: T) -> Result<Value, DispatchError> {
        serde_json::to_value(value).map_err(|error| DispatchError::Transport {
            detail: format!("journal read result cannot be encoded: {error}"),
        })
    }
    fn string<'a>(params: &'a Map<String, Value>, field: &str) -> Result<&'a str, DispatchError> {
        params
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| DispatchError::Transport {
                detail: format!("journal read parameter {field:?} is missing"),
            })
    }
    match read {
        "list_events_page" => {
            let filter: EventFilter =
                serde_json::from_value(params.get("filter").cloned().unwrap_or(json!({})))
                    .map_err(|error| transport(read, error))?;
            encode(event_page(dispatch, filter)?)
        }
        "list_events" => {
            let filter: EventFilter =
                serde_json::from_value(params.get("filter").cloned().unwrap_or(json!({})))
                    .map_err(|error| DispatchError::Transport {
                        detail: format!("journal read filter is invalid: {error}"),
                    })?;
            encode(dispatch.list_events(&filter)?)
        }
        "get_event" => encode(dispatch.get_event(string(params, "event_id")?)?),
        "list_queue_items" => encode(dispatch.list_queue_items()?),
        "session_queue_items" => encode(JournalRead::session_queue_items(
            dispatch,
            string(params, "session_id")?,
        )?),
        "queue_item" => {
            let id: QueueItemId =
                string(params, "id")?
                    .parse()
                    .map_err(|_error| DispatchError::Transport {
                        detail: "journal read queue item id is invalid".to_owned(),
                    })?;
            encode(dispatch.queue_item(&id)?)
        }
        "list_attempts" => encode(dispatch.list_attempts()?),
        "list_sessions" => encode(dispatch.list_sessions()?),
        "session_status" => {
            let id: SessionId = string(params, "session_id")?.parse().map_err(|_error| {
                DispatchError::Transport {
                    detail: "journal read session id is invalid".to_owned(),
                }
            })?;
            encode(dispatch.session_status(&id)?)
        }
        "trace_object" => encode(dispatch.trace_object(string(params, "identifier")?)?),
        other => Err(DispatchError::Transport {
            detail: format!("unknown journal read {other:?}"),
        }),
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

#[derive(Deserialize, Serialize)]
struct EventPage {
    events: Vec<Event>,
    before_cursor: Option<u64>,
}

fn event_page(dispatch: &Dispatch, mut filter: EventFilter) -> Result<EventPage, DispatchError> {
    const PAGE_BYTES: usize = 7 * 1024 * 1024;
    if filter.before_cursor.is_none() {
        let latest = dispatch.list_events(&EventFilter {
            limit: Some(1),
            newest_first: true,
            ..filter.clone()
        })?;
        let Some(event) = latest.first() else {
            return Ok(EventPage {
                events: Vec::new(),
                before_cursor: None,
            });
        };
        filter.before_cursor = event.cursor.and_then(|cursor| cursor.checked_add(1));
    }
    filter.limit = Some(filter.limit.unwrap_or(128).min(128));
    let mut bytes = 0;
    let mut events = Vec::new();
    for event in dispatch.list_events(&filter)? {
        let size = serde_json::to_vec(&event)
            .map_err(|error| transport("list_events", error))?
            .len()
            + 1;
        if bytes + size > PAGE_BYTES {
            if events.is_empty() {
                return Err(transport(
                    "list_events",
                    format!("event {} exceeds the journal response size limit", event.id),
                ));
            }
            break;
        }
        bytes += size;
        events.push(event);
    }
    Ok(EventPage {
        events,
        before_cursor: filter.before_cursor,
    })
}
