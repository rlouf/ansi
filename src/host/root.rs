//! What a trusted client finds at the root of the namespace, beside the
//! actors it attaches to by session id: the runtime's identity, its journal,
//! and the project revisions it retains.
//!
//! A frontend reads and steers one session through `/agents/self`. What is
//! not about one session lives here: reading the journal at large, appending
//! a fact, fetching or recording a revision. These are files for the host's
//! own clients; a private connection, a guest's, cannot walk to them, and the
//! namespace enforces that, not this module.

use std::io;
use std::sync::Arc;

use ansi_ninep::{Control, Entry, Listing, View};
use serde_json::{Map, Value, json};

use super::server::ApplicationState;

/// The root entries for `state`, served by the runtime `instance_id` names.
pub(crate) fn entries(state: &Arc<ApplicationState>, instance_id: &str) -> Vec<(String, Entry)> {
    vec![
        (
            "status".to_owned(),
            Entry::View(Arc::new(Status {
                instance_id: instance_id.to_owned(),
            })),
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

/// `status`: which runtime this is.
struct Status {
    instance_id: String,
}

impl View for Status {
    fn read(&self) -> io::Result<Vec<u8>> {
        Ok(line(&json!({"instance_id": self.instance_id})))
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
