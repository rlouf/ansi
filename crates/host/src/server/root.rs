//! What a trusted client finds at the root of the namespace, beside the
//! actors it attaches to by session id: the runtime's identity and controls,
//! its journal, every session, plugin leases, and the project revisions it
//! retains.
//!
//! A frontend reads and steers one session through `/agents/self`. What is
//! not about one session lives here. Each thing is a file: one event at
//! `journal/events/ID`, one object at `journal/objects/ID`, one queue item
//! at `journal/queue/ID/` with its attempts beside it, one session at
//! `sessions/ID/` in the shape `/agents/self` has. A filtered read of events
//! is the one question a directory cannot answer, so `journal/query` takes
//! the filter as a line and answers with the events, the way Plan 9's
//! connection server answers a query. These are files for the host's own
//! clients; a private connection, a guest's, cannot walk to them, and the
//! namespace enforces that, not this module.

use std::io;
use std::sync::Arc;

use ansi_dispatch::{Dispatch, DispatchError, QueueItemId};
use ansi_journal::EventFilter;
use ansi_ninep::{Control, Entry, Listing, Reader, Stream, View, Wake};
use serde_json::{Value, json};

use super::ApplicationState;
use crate::agents::Directories;
use crate::documents::{line, lines, record};
use crate::journal_read::JournalRead;

/// Asks the host process to stop.
pub(crate) type Shutdown = Arc<dyn Fn() + Send + Sync>;

/// The root entries for `state`, served by the runtime `instance_id` names.
pub(crate) fn entries(
    state: &Arc<ApplicationState>,
    instance_id: &str,
    shutdown: Shutdown,
    directories: Arc<Directories>,
) -> Vec<(String, Entry)> {
    vec![
        (
            "now".to_owned(),
            Entry::View(Arc::new(crate::services::namespace::Now)),
        ),
        (
            "version".to_owned(),
            Entry::View(Arc::new(crate::services::namespace::Version)),
        ),
        (
            "status".to_owned(),
            Entry::View(Arc::new(Status {
                state: Arc::clone(state),
                instance_id: instance_id.to_owned(),
            })),
        ),
        (
            "ctl".to_owned(),
            Entry::Control(Arc::new(Ctl {
                state: Arc::clone(state),
                shutdown,
            })),
        ),
        (
            "journal".to_owned(),
            directory(vec![
                (
                    "publish".to_owned(),
                    Entry::Control(Arc::new(Publish(Arc::clone(state)))),
                ),
                (
                    "query".to_owned(),
                    Entry::Control(Arc::new(Query(Arc::clone(state)))),
                ),
                (
                    "requeue".to_owned(),
                    Entry::Control(Arc::new(Requeue(Arc::clone(state)))),
                ),
                (
                    "stream".to_owned(),
                    Entry::Stream(Arc::new(JournalStream(Arc::clone(state)))),
                ),
                (
                    "events".to_owned(),
                    Entry::Directory(Arc::new(Objects {
                        state: Arc::clone(state),
                        kind: ObjectKind::Event,
                    })),
                ),
                (
                    "objects".to_owned(),
                    Entry::Directory(Arc::new(Objects {
                        state: Arc::clone(state),
                        kind: ObjectKind::Trace,
                    })),
                ),
                (
                    "queue".to_owned(),
                    Entry::Directory(Arc::new(Queue(Arc::clone(state)))),
                ),
                (
                    "attempts".to_owned(),
                    Entry::View(Arc::new(Attempts(Arc::clone(state)))),
                ),
            ]),
        ),
        (
            "consumers".to_owned(),
            Entry::Directory(Arc::new(Consumers(Arc::clone(state)))),
        ),
        (
            "sessions".to_owned(),
            Entry::Directory(Arc::new(Sessions {
                state: Arc::clone(state),
                directories,
            })),
        ),
        (
            "plugins".to_owned(),
            directory(vec![
                (
                    "lease".to_owned(),
                    Entry::Control(Arc::new(Lease(Arc::clone(state)))),
                ),
                (
                    "release".to_owned(),
                    Entry::Control(Arc::new(Release(Arc::clone(state)))),
                ),
            ]),
        ),
        (
            "project".to_owned(),
            directory(vec![
                (
                    "record".to_owned(),
                    Entry::Control(Arc::new(Record(Arc::clone(state)))),
                ),
                (
                    "revisions".to_owned(),
                    Entry::Directory(Arc::new(Revisions(Arc::clone(state)))),
                ),
            ]),
        ),
    ]
}

fn directory(entries: Vec<(String, Entry)>) -> Entry {
    Entry::Directory(Arc::new(Static(entries)))
}

/// A directory whose children are fixed at mount.
struct Static(Vec<(String, Entry)>);

impl Listing for Static {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(self.0.clone())
    }
    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        Ok(self
            .0
            .iter()
            .find(|(known, _entry)| known == name)
            .map(|(_name, entry)| entry.clone()))
    }
}

/// A read on the reader pool, with a missing thing reported as not found.
fn read<T: Send + 'static>(
    state: &ApplicationState,
    read: impl FnOnce(&Dispatch) -> Result<T, DispatchError> + Send + 'static,
) -> io::Result<T> {
    state.read_journal(read).map_err(io::Error::other)
}

fn absent() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "no such entry")
}

/// A JSON document computed on open by one read.
struct Document<F>(F);

impl<F> View for Document<F>
where
    F: Fn() -> io::Result<Vec<u8>> + Send + Sync,
{
    fn read(&self) -> io::Result<Vec<u8>> {
        (self.0)()
    }
}

fn view(read: impl Fn() -> io::Result<Vec<u8>> + Send + Sync + 'static) -> Entry {
    Entry::View(Arc::new(Document(read)))
}

/// `status`: which runtime this is, and what it serves.
struct Status {
    state: Arc<ApplicationState>,
    instance_id: String,
}

impl View for Status {
    fn read(&self) -> io::Result<Vec<u8>> {
        let mut status = self.state.status_document().map_err(io::Error::other)?;
        status["instance_id"] = Value::String(self.instance_id.clone());
        Ok(line(&status))
    }
}

/// `ctl`: the runtime's own controls, one per line: `{"op":"serve"}` loads
/// the workspace's agents and serves them, `{"op":"reload"}` loads them for
/// future ingress, `{"op":"shutdown"}` stops the host once the reply is out.
struct Ctl {
    state: Arc<ApplicationState>,
    shutdown: Shutdown,
}

impl Control for Ctl {
    fn write(&self, line_bytes: &[u8]) -> io::Result<Vec<u8>> {
        let request = record(line_bytes)?;
        let reply = match request.get("op").and_then(Value::as_str) {
            Some("serve") => self.state.serve_workspace().map_err(io::Error::other)?,
            Some("reload") => self.state.reload_project().map_err(io::Error::other)?,
            Some("shutdown") => {
                (self.shutdown)();
                json!({"stopping": true})
            }
            _other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "op must be serve, reload, or shutdown",
                ));
            }
        };
        Ok(line(&reply))
    }
}

/// `journal/publish`: one fact per line from outside the runtime, routed by
/// the project's rules and answered with the retained event's identity. A
/// fact about a session is refused here; its session's `ctl` takes it.
struct Publish(Arc<ApplicationState>);

impl Control for Publish {
    fn write(&self, line_bytes: &[u8]) -> io::Result<Vec<u8>> {
        let result = self
            .0
            .publish_fact(record(line_bytes)?)
            .map_err(io::Error::other)?;
        Ok(line(&result))
    }
}

/// `journal/query`: an event filter written as one line, the matching events
/// read back one per line in cursor order.
struct Query(Arc<ApplicationState>);

impl Control for Query {
    fn write(&self, line_bytes: &[u8]) -> io::Result<Vec<u8>> {
        let filter: EventFilter = serde_json::from_slice(line_bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        lines(read(&self.0, move |dispatch| {
            dispatch.list_events(&filter)
        })?)
    }
}

/// `journal/requeue`: re-enqueues a terminal failed, cancelled, or
/// dead-lettered queue item through the runtime actor.
struct Requeue(Arc<ApplicationState>);

impl Control for Requeue {
    fn write(&self, line_bytes: &[u8]) -> io::Result<Vec<u8>> {
        let result = self
            .0
            .requeue_queue_item(record(line_bytes)?)
            .map_err(io::Error::other)?;
        Ok(line(&result))
    }
}

/// `journal/stream`: every durable journal event in cursor order as a growing
/// JSONL stream. The offset of the first read is the cursor to start after.
struct JournalStream(Arc<ApplicationState>);

impl Stream for JournalStream {
    fn open(&self) -> io::Result<Box<dyn Reader>> {
        Ok(Box::new(JournalStreamReader {
            state: Arc::clone(&self.0),
            base: None,
            served: 0,
            next_cursor: 0,
            buffered: Vec::new(),
        }))
    }
}

struct JournalStreamReader {
    state: Arc<ApplicationState>,
    base: Option<u64>,
    served: u64,
    next_cursor: u64,
    buffered: Vec<u8>,
}

impl Reader for JournalStreamReader {
    fn read(&mut self, offset: u64, count: u32) -> io::Result<Option<Vec<u8>>> {
        let base = match self.base {
            Some(base) => base,
            None => {
                self.base = Some(offset);
                self.next_cursor = offset;
                offset
            }
        };
        if offset.checked_sub(base) != Some(self.served) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "journal/stream must be read sequentially from the first offset",
            ));
        }
        if self.buffered.is_empty() {
            let after = self.next_cursor;
            let events = read(&self.state, move |dispatch| {
                dispatch.list_events(&EventFilter {
                    after_cursor: Some(after),
                    limit: Some(128),
                    ..EventFilter::default()
                })
            })?;
            if events.is_empty() {
                return Ok(None);
            }
            for event in &events {
                if let Some(cursor) = event.cursor {
                    self.next_cursor = self.next_cursor.max(cursor);
                }
                serde_json::to_writer(&mut self.buffered, event).map_err(io::Error::other)?;
                self.buffered.push(b'\n');
            }
        }
        let taken = (count as usize).min(self.buffered.len());
        let bytes: Vec<u8> = self.buffered.drain(..taken).collect();
        self.served += bytes.len() as u64;
        Ok(Some(bytes))
    }

    fn wake(&self) -> Wake {
        self.state.runtime().readers_wake()
    }
}

#[derive(Clone, Copy)]
enum ObjectKind {
    /// `journal/events/ID`: one event.
    Event,
    /// `journal/objects/ID`: one retained substrate object.
    Trace,
}

/// A directory of things by id that is not enumerable: a client asks for
/// the id it holds.
struct Objects {
    state: Arc<ApplicationState>,
    kind: ObjectKind,
}

impl Listing for Objects {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(Vec::new())
    }
    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let id = name.to_owned();
        let state = Arc::clone(&self.state);
        let present = match self.kind {
            ObjectKind::Event => {
                let id = id.clone();
                read(&state, move |dispatch| dispatch.get_event(&id))?.is_some()
            }
            ObjectKind::Trace => {
                let id = id.clone();
                read(&state, move |dispatch| dispatch.trace_object(&id))?.is_some()
            }
        };
        if !present {
            return Ok(None);
        }
        let kind = self.kind;
        Ok(Some(view(move || {
            let id = id.clone();
            let value = match kind {
                ObjectKind::Event => {
                    read(&state, move |dispatch| dispatch.get_event(&id))?.map(serde_json::to_value)
                }
                ObjectKind::Trace => read(&state, move |dispatch| dispatch.trace_object(&id))?
                    .map(serde_json::to_value),
            };
            let value = value.ok_or_else(absent)?.map_err(io::Error::other)?;
            Ok(line(&value))
        })))
    }
}

/// `journal/queue/`: every queue item by id, each a directory of its
/// `item.json` and `attempts`.
struct Queue(Arc<ApplicationState>);

impl Queue {
    fn item(&self, id: QueueItemId) -> Entry {
        let state = Arc::clone(&self.0);
        let record = {
            let (state, id) = (Arc::clone(&state), id.clone());
            view(move || {
                let id = id.clone();
                let item =
                    read(&state, move |dispatch| dispatch.queue_item(&id))?.ok_or_else(absent)?;
                Ok(line(&serde_json::to_value(item).map_err(io::Error::other)?))
            })
        };
        let attempts = view(move || {
            let id = id.clone();
            lines(read(&state, move |dispatch| dispatch.attempts_for(&id))?)
        });
        directory(vec![
            ("item.json".to_owned(), record),
            ("attempts".to_owned(), attempts),
        ])
    }
}

impl Listing for Queue {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(read(&self.0, |dispatch| dispatch.list_queue_items())?
            .into_iter()
            .map(|item| (item.id().as_str().to_owned(), self.item(item.id().clone())))
            .collect())
    }
    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let Ok(id) = name.parse::<QueueItemId>() else {
            return Ok(None);
        };
        let lookup = id.clone();
        if read(&self.0, move |dispatch| dispatch.queue_item(&lookup))?.is_none() {
            return Ok(None);
        }
        Ok(Some(self.item(id)))
    }
}

/// `journal/attempts`: every attempt, one per line.
struct Attempts(Arc<ApplicationState>);

impl View for Attempts {
    fn read(&self) -> io::Result<Vec<u8>> {
        lines(read(&self.0, |dispatch| dispatch.list_attempts())?)
    }
}

/// `sessions/`: every session by id, each the directory `/agents/self`
/// shows it as, plus `incomplete`, the children whose setup never finished.
/// A lookup takes a session id, a session's name, or an unambiguous prefix.
struct Sessions {
    state: Arc<ApplicationState>,
    directories: Arc<Directories>,
}

impl Sessions {
    /// Every id a client may name: sessions, sessions with a first turn,
    /// and children whose setup never finished; and the names sessions go by.
    fn known(&self) -> io::Result<(Vec<String>, std::collections::BTreeMap<String, String>)> {
        read(&self.state, |dispatch| {
            let projection = crate::Projection::new(dispatch);
            let mut ids: std::collections::BTreeSet<String> = dispatch
                .list_sessions()?
                .iter()
                .map(|session| session.session_id().as_str().to_owned())
                .collect();
            ids.extend(projection.first_turns()?.into_keys());
            let children = crate::runtime_services::delegations(dispatch)?;
            for setup in crate::runtime_services::incomplete_delegations(dispatch, &children)? {
                if let Some(id) = setup.get("id").and_then(Value::as_str) {
                    ids.insert(id.to_owned());
                }
            }
            Ok((ids.into_iter().collect(), projection.session_names()?))
        })
    }

    /// `sessions/index`: one line per session, what a picker or a resume
    /// needs, computed in one pass.
    fn index(&self) -> Entry {
        let state = Arc::clone(&self.state);
        view(move || {
            let revisions = Arc::clone(&state);
            let entries = read(&state, move |dispatch| {
                crate::session_index(dispatch, |revision_id| {
                    revisions
                        .load_revision(revision_id)
                        .ok()
                        .flatten()
                        .map(|revision| revision.project_root().to_path_buf())
                })
            })?;
            lines(entries)
        })
    }

    fn incomplete(&self) -> Entry {
        let state = Arc::clone(&self.state);
        view(move || {
            let setups = read(&state, |dispatch| {
                let children = crate::runtime_services::delegations(dispatch)?;
                crate::runtime_services::incomplete_delegations(dispatch, &children)
            })?;
            Ok(line(&Value::Array(setups)))
        })
    }
}

impl Listing for Sessions {
    /// The sessions the runtime has a record of; a shell that only bound
    /// itself, or a session that has not begun, is reached by name below.
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let ids: Vec<String> = read(&self.state, |dispatch| {
            Ok(dispatch
                .list_sessions()?
                .iter()
                .map(|session| session.session_id().as_str().to_owned())
                .collect())
        })?;
        let mut entries = vec![
            ("index".to_owned(), self.index()),
            ("incomplete".to_owned(), self.incomplete()),
        ];
        for id in ids {
            entries.push((id.clone(), self.directories.session(&id)?));
        }
        Ok(entries)
    }

    /// A known id, then a session's name, then an unambiguous prefix; and
    /// failing those, an id of the shape the runtime mints, for a session
    /// that exists only as a shell's binding or does not exist until its
    /// first turn is queued. Anything else is not found at the walk.
    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        if name == "index" {
            return Ok(Some(self.index()));
        }
        if name == "incomplete" {
            return Ok(Some(self.incomplete()));
        }
        let (ids, names) = self.known()?;
        if ids.iter().any(|id| id == name) {
            return Ok(Some(self.directories.session(name)?));
        }
        let mut selected: Option<&str> = None;
        for id in &ids {
            if !id.starts_with(name) && names.get(id).map(String::as_str) != Some(name) {
                continue;
            }
            if selected.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("ambiguous session ID {name:?}; use a longer prefix"),
                ));
            }
            selected = Some(id);
        }
        if let Some(id) = selected {
            return Ok(Some(self.directories.session(id)?));
        }
        let minted = (name.starts_with("session-") || name.starts_with("shell-"))
            && name.len() <= 128
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
        if !minted {
            return Ok(None);
        }
        Ok(Some(self.directories.session(name)?))
    }
}

/// `plugins/lease`: `{"session":ID,"pid":N}` leases the plugin programs
/// for a person's shell; the reply names the lease and its secret's file.
struct Lease(Arc<ApplicationState>);

impl Control for Lease {
    fn write(&self, line_bytes: &[u8]) -> io::Result<Vec<u8>> {
        let request = record(line_bytes)?;
        let session = request
            .get("session")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "a lease names a session")
            })?;
        let pid = request
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid > 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a lease names a pid"))?;
        let reply = self
            .0
            .lease_plugins(session, pid)
            .map_err(io::Error::other)?;
        Ok(line(&reply))
    }
}

/// `plugins/release`: `{"lease_id":ID}` ends a lease.
struct Release(Arc<ApplicationState>);

impl Control for Release {
    fn write(&self, line_bytes: &[u8]) -> io::Result<Vec<u8>> {
        let request = record(line_bytes)?;
        let lease_id = request
            .get("lease_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "a release names a lease")
            })?;
        Ok(line(&self.0.release_plugins(lease_id)))
    }
}

/// `project/record`: a revision a frontend compiled, retained so turns can
/// pin it; the reply names it.
struct Record(Arc<ApplicationState>);

impl Control for Record {
    fn write(&self, line_bytes: &[u8]) -> io::Result<Vec<u8>> {
        let revision: crate::ProjectRevision = serde_json::from_slice(line_bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        self.0
            .record_revision(&revision)
            .map_err(io::Error::other)?;
        Ok(line(&json!({"revision_id": revision.revision_id()})))
    }
}

/// `project/revisions/ID`: a retained revision as `revision.json`, and the
/// skills its project root offers as `skills.json`. Not enumerable: a
/// client asks for the revision a session pinned.
struct Revisions(Arc<ApplicationState>);

impl Listing for Revisions {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(Vec::new())
    }
    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let Some(revision) = self.0.load_revision(name).map_err(io::Error::other)? else {
            return Ok(None);
        };
        let revision = Arc::new(revision);
        let record = {
            let revision = Arc::clone(&revision);
            view(move || {
                Ok(line(
                    &serde_json::to_value(&*revision).map_err(io::Error::other)?,
                ))
            })
        };
        let skills = view(move || {
            let skills = crate::skills::discover_skills(revision.project_root());
            Ok(line(&json!({
                "skills": skills.skills,
                "diagnostics": skills.diagnostics,
            })))
        });
        Ok(Some(directory(vec![
            ("revision.json".to_owned(), record),
            ("skills.json".to_owned(), skills),
        ])))
    }
}

/// `consumers/NAME/`: durable journal cursor checkpoint for an external
/// consumer (`cursor` reads the current checkpoint; `ctl` sets it).
struct Consumers(Arc<ApplicationState>);

impl Listing for Consumers {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let cursors = self.0.list_consumer_cursors().map_err(io::Error::other)?;
        let mut out = Vec::with_capacity(cursors.len());
        for (name, _) in cursors {
            out.push((name.clone(), consumer_directory(Arc::clone(&self.0), name)));
        }
        Ok(out)
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        if self.0.consumer_cursor(name).is_err() {
            return Ok(None);
        }
        Ok(Some(consumer_directory(
            Arc::clone(&self.0),
            name.to_owned(),
        )))
    }
}

fn consumer_directory(state: Arc<ApplicationState>, name: String) -> Entry {
    let cursor_view = {
        let state = Arc::clone(&state);
        let name = name.clone();
        view(move || {
            let cursor = state.consumer_cursor(&name).map_err(io::Error::other)?;
            Ok(line(&json!({"consumer": name, "cursor": cursor})))
        })
    };
    let ctl = Entry::Control(Arc::new(ConsumerCtl { state, name }));
    directory(vec![
        ("cursor".to_owned(), cursor_view),
        ("ctl".to_owned(), ctl),
    ])
}

struct ConsumerCtl {
    state: Arc<ApplicationState>,
    name: String,
}

impl Control for ConsumerCtl {
    fn write(&self, line_bytes: &[u8]) -> io::Result<Vec<u8>> {
        let text = std::str::from_utf8(line_bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?
            .trim();
        let cursor = if let Ok(n) = text.parse::<u64>() {
            n
        } else {
            let request = record(line_bytes)?;
            request
                .get("cursor")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "cursor must be a non-negative integer or {\"cursor\": N}",
                    )
                })?
        };
        let saved = self
            .state
            .set_consumer_cursor(&self.name, cursor)
            .map_err(io::Error::other)?;
        Ok(line(&json!({"consumer": self.name, "cursor": saved})))
    }
}
