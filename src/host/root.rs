//! What a trusted client finds at the root of the namespace, beside the
//! actors it attaches to by session id: the runtime's identity, its journal,
//! and the project revisions it retains.
//!
//! A frontend reads and steers one session through `/agents/self`. What is
//! not about one session lives here: reading the journal at large, appending
//! a fact, fetching or recording a revision, the full session-control
//! vocabulary `ansi sessions` speaks, plugin leases for a person's shell,
//! and the runtime's own `ctl`. These are files for the host's own clients;
//! a private connection, a guest's, cannot walk to them, and the namespace
//! enforces that, not this module.

use std::io;
use std::sync::Arc;

use ansi_ninep::{Control, Entry, Listing, View};
use serde_json::{Map, Value, json};

use super::server::ApplicationState;

/// Asks the host process to stop.
pub(crate) type Shutdown = Arc<dyn Fn() + Send + Sync>;

/// The root entries for `state`, served by the runtime `instance_id` names.
pub(crate) fn entries(
    state: &Arc<ApplicationState>,
    instance_id: &str,
    shutdown: Shutdown,
) -> Vec<(String, Entry)> {
    vec![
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
            "sessions".to_owned(),
            directory(vec![(
                "ctl".to_owned(),
                Entry::Control(Arc::new(Sessions(Arc::clone(state)))),
            )]),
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
            "journal".to_owned(),
            directory(vec![
                (
                    "read".to_owned(),
                    Entry::Control(Arc::new(JournalRead(Arc::clone(state)))),
                ),
                (
                    "publish".to_owned(),
                    Entry::Control(Arc::new(Publish(Arc::clone(state)))),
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

fn line(value: &Value) -> Vec<u8> {
    format!("{value}\n").into_bytes()
}

fn record(line: &[u8]) -> io::Result<Map<String, Value>> {
    match serde_json::from_slice(line) {
        Ok(Value::Object(record)) => Ok(record),
        Ok(_other) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a request is one JSON object per line",
        )),
        Err(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
    }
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

/// `sessions/ctl`: one session-control request per line, in the vocabulary
/// `ansi sessions` speaks, `{"action":...}` with the action's fields.
struct Sessions(Arc<ApplicationState>);

impl Control for Sessions {
    fn write(&self, line_bytes: &[u8]) -> io::Result<Vec<u8>> {
        let reply = self
            .0
            .session_control(record(line_bytes)?)
            .map_err(io::Error::other)?;
        Ok(line(&reply))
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

/// `journal/read`: one journal read per line, `{"read":NAME,"params":{...}}`,
/// answered from the reader pool with the read's result.
struct JournalRead(Arc<ApplicationState>);

impl Control for JournalRead {
    fn write(&self, line_bytes: &[u8]) -> io::Result<Vec<u8>> {
        let request = record(line_bytes)?;
        let read = request
            .get("read")
            .and_then(Value::as_str)
            .filter(|read| !read.is_empty())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a read names itself"))?;
        let params = request
            .get("params")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let result = self.0.answer_read(read, params).map_err(io::Error::other)?;
        Ok(line(&result))
    }
}

/// `journal/publish`: one fact per line, appended through the runtime as
/// ingress and answered with the retained event's identity.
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

/// `project/record`: a revision a frontend compiled, retained so turns can
/// pin it; the reply names it.
struct Record(Arc<ApplicationState>);

impl Control for Record {
    fn write(&self, line_bytes: &[u8]) -> io::Result<Vec<u8>> {
        let revision: super::ProjectRevision = serde_json::from_slice(line_bytes)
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
        Ok(Some(directory(vec![
            (
                "revision.json".to_owned(),
                Entry::View(Arc::new(RevisionFile(Arc::clone(&revision)))),
            ),
            (
                "skills.json".to_owned(),
                Entry::View(Arc::new(SkillsFile(revision))),
            ),
        ])))
    }
}

struct RevisionFile(Arc<super::ProjectRevision>);

impl View for RevisionFile {
    fn read(&self) -> io::Result<Vec<u8>> {
        Ok(line(
            &serde_json::to_value(&*self.0).map_err(io::Error::other)?,
        ))
    }
}

struct SkillsFile(Arc<super::ProjectRevision>);

impl View for SkillsFile {
    fn read(&self) -> io::Result<Vec<u8>> {
        let skills = super::interactive::discover_skills(self.0.project_root());
        Ok(line(&json!({
            "skills": skills.skills,
            "diagnostics": skills.diagnostics,
        })))
    }
}
