//! Per-session Plan 9 mounts over other agents' sessions and authored assets
//! (`/agents/<slug>/{sessions,AGENT.md,bin,hooks,skills}`).
//!
//! Declared in `AGENT.md` frontmatter under `mounts:`:
//! - `sessions` is always read-only and backed directly by the SQLite journal.
//! - `AGENT.md` parses and validates edits via `ansi_manifest::parse_agent`
//!   and enforces a no-privilege-escalation invariant on frontmatter grants.
//! - `bin/`, `hooks/`, and `skills/` are scoped to the target agent directory
//!   on disk (rejecting traversal, symlinks, invalid `SKILL.md`, and
//!   automatically promoting single-file `agents/<slug>.md` when creating
//!   directory assets).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use ansi_manifest::{
    AgentMountResource, AgentSpec, MountMode, MountSpec, parse_agent, parse_skill,
};
use ansi_ninep::{Entry, Listing, MutableDirectory, MutableFile, View};
use serde_json::{Value, json};

use crate::Projection;
use crate::documents::document;
use crate::journal_read::SharedReaders;
use crate::project_revision::agents::global_agents_dir;

const MAX_AGENT_FILE_BYTES: usize = 1024 * 1024;

/// Dynamic `/agents` directory mounted on each actor, holding only the target
/// agents granted by that agent's `mounts:` declarations (empty by default).
#[derive(Default)]
pub(crate) struct AgentMountsDirectory {
    entries: RwLock<BTreeMap<String, Entry>>,
}

impl AgentMountsDirectory {
    pub(crate) fn replace(&self, mounts: BTreeMap<String, Entry>) -> io::Result<()> {
        *self
            .entries
            .write()
            .map_err(|_poison| io::Error::other("agent mounts lock poisoned"))? = mounts;
        Ok(())
    }
}

impl Listing for AgentMountsDirectory {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let guard = self
            .entries
            .read()
            .map_err(|_poison| io::Error::other("agent mounts lock poisoned"))?;
        Ok(guard
            .iter()
            .map(|(slug, entry)| (slug.clone(), entry.clone()))
            .collect())
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let guard = self
            .entries
            .read()
            .map_err(|_poison| io::Error::other("agent mounts lock poisoned"))?;
        Ok(guard.get(name).cloned())
    }
}

/// Builds per-target-agent `/agents/<slug>` directory entries for one session's
/// declared `mounts:`.
pub(crate) fn build_agent_mounts(
    mounts: &[MountSpec],
    project_root: &Path,
    readers: Arc<SharedReaders>,
) -> BTreeMap<String, Entry> {
    let mut grouped: BTreeMap<String, Vec<MountSpec>> = BTreeMap::new();
    for mount in mounts {
        grouped
            .entry(mount.agent.clone())
            .or_default()
            .push(mount.clone());
    }
    let mut entries = BTreeMap::new();
    for (slug, specs) in grouped {
        let allow_global = specs.iter().all(|mount| mount.mode == MountMode::Ro);
        let agents_dir = resolve_agents_dir(project_root, &slug, allow_global);
        entries.insert(
            slug.clone(),
            Entry::Directory(Arc::new(MountedAgentDir {
                slug,
                agents_dir,
                mounts: specs,
                readers: Arc::clone(&readers),
            })),
        );
    }
    entries
}

fn resolve_agents_dir(project_root: &Path, slug: &str, allow_global: bool) -> PathBuf {
    let local = project_root.join("agents");
    if agent_exists_in(&local, slug) {
        return local;
    }
    if allow_global
        && let Some(global) = global_agents_dir()
        && agent_exists_in(&global, slug)
    {
        return global;
    }
    local
}

fn agent_exists_in(agents_dir: &Path, slug: &str) -> bool {
    agents_dir.join(slug).join("AGENT.md").is_file()
        || agents_dir.join(format!("{slug}.md")).is_file()
}

struct MountedAgentDir {
    slug: String,
    agents_dir: PathBuf,
    mounts: Vec<MountSpec>,
    readers: Arc<SharedReaders>,
}

impl MountedAgentDir {
    fn entry_for(&self, mount: &MountSpec) -> Entry {
        let writable = mount.mode == MountMode::Rw;
        match mount.resource {
            AgentMountResource::Sessions => Entry::Directory(Arc::new(TargetSessionsDir {
                target_slug: self.slug.clone(),
                readers: Arc::clone(&self.readers),
            })),
            AgentMountResource::AgentMd => {
                let file = Arc::new(AgentMdFile {
                    agents_dir: self.agents_dir.clone(),
                    slug: self.slug.clone(),
                });
                if writable {
                    Entry::MutableFile(file)
                } else {
                    Entry::View(file)
                }
            }
            AgentMountResource::Bin => {
                let dir = Arc::new(ScopedAssetDir {
                    agents_dir: self.agents_dir.clone(),
                    slug: self.slug.clone(),
                    subdir: PathBuf::from("bin"),
                    writable,
                    allow_subdirs: false,
                    default_exec: true,
                    skill_root: false,
                    skill_name: None,
                });
                if writable {
                    Entry::MutableDirectory(dir)
                } else {
                    Entry::Directory(dir)
                }
            }
            AgentMountResource::Hooks => {
                let dir = Arc::new(ScopedAssetDir {
                    agents_dir: self.agents_dir.clone(),
                    slug: self.slug.clone(),
                    subdir: PathBuf::from("hooks"),
                    writable,
                    allow_subdirs: false,
                    default_exec: true,
                    skill_root: false,
                    skill_name: None,
                });
                if writable {
                    Entry::MutableDirectory(dir)
                } else {
                    Entry::Directory(dir)
                }
            }
            AgentMountResource::Skills => {
                let dir = Arc::new(ScopedAssetDir {
                    agents_dir: self.agents_dir.clone(),
                    slug: self.slug.clone(),
                    subdir: PathBuf::from("skills"),
                    writable,
                    allow_subdirs: true,
                    default_exec: false,
                    skill_root: true,
                    skill_name: None,
                });
                if writable {
                    Entry::MutableDirectory(dir)
                } else {
                    Entry::Directory(dir)
                }
            }
        }
    }
}

impl Listing for MountedAgentDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(self
            .mounts
            .iter()
            .map(|mount| (mount.resource.as_str().to_owned(), self.entry_for(mount)))
            .collect())
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        Ok(self
            .mounts
            .iter()
            .find(|mount| mount.resource.as_str() == name)
            .map(|mount| self.entry_for(mount)))
    }
}

// ---------------------------------------------------------------------------
// Read-only journal projection: /agents/<slug>/sessions/
// ---------------------------------------------------------------------------

struct TargetSessionsDir {
    target_slug: String,
    readers: Arc<SharedReaders>,
}

impl TargetSessionsDir {
    fn matching_sessions(&self) -> io::Result<Vec<ansi_dispatch::Session>> {
        let slug = self.target_slug.as_str();
        self.readers.read(|dispatch| {
            let mut sessions: Vec<_> = dispatch
                .list_sessions()
                .map_err(io::Error::other)?
                .into_iter()
                .filter(|session| session.agent_id() == Some(slug))
                .collect();
            sessions
                .sort_by(|left, right| right.session_id().as_str().cmp(left.session_id().as_str()));
            Ok(sessions)
        })
    }
}

impl Listing for TargetSessionsDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let sessions = self.matching_sessions()?;
        let mut out = Vec::with_capacity(sessions.len() + 1);
        out.push((
            "index.json".to_owned(),
            Entry::View(Arc::new(SessionsIndexView {
                target_slug: self.target_slug.clone(),
                readers: Arc::clone(&self.readers),
            })),
        ));
        for session in sessions {
            let id = session.session_id().as_str().to_owned();
            out.push((
                id.clone(),
                Entry::Directory(Arc::new(ReadOnlySessionDir {
                    session_id: id,
                    target_slug: self.target_slug.clone(),
                    readers: Arc::clone(&self.readers),
                })),
            ));
        }
        Ok(out)
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        if name == "index.json" {
            return Ok(Some(Entry::View(Arc::new(SessionsIndexView {
                target_slug: self.target_slug.clone(),
                readers: Arc::clone(&self.readers),
            }))));
        }
        let exists = self
            .matching_sessions()?
            .into_iter()
            .any(|session| session.session_id().as_str() == name);
        if !exists {
            return Ok(None);
        }
        Ok(Some(Entry::Directory(Arc::new(ReadOnlySessionDir {
            session_id: name.to_owned(),
            target_slug: self.target_slug.clone(),
            readers: Arc::clone(&self.readers),
        }))))
    }
}

struct SessionsIndexView {
    target_slug: String,
    readers: Arc<SharedReaders>,
}

impl View for SessionsIndexView {
    fn read(&self) -> io::Result<Vec<u8>> {
        let slug = self.target_slug.as_str();
        self.readers.read(|dispatch| {
            let projection = Projection::new(dispatch);
            let names = projection.session_names().map_err(io::Error::other)?;
            let mut items = Vec::new();
            for session in dispatch.list_sessions().map_err(io::Error::other)? {
                if session.agent_id() != Some(slug) {
                    continue;
                }
                let id = session.session_id().as_str().to_owned();
                let turns = projection.turns(&id).map_err(io::Error::other)?;
                items.push(json!({
                    "session_id": id,
                    "name": names.get(session.session_id().as_str()),
                    "agent": slug,
                    "status": session.status(),
                    "turn_count": turns.len(),
                }));
            }
            document(&Value::Array(items))
        })
    }
}

struct ReadOnlySessionDir {
    session_id: String,
    target_slug: String,
    readers: Arc<SharedReaders>,
}

impl Listing for ReadOnlySessionDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(vec![
            (
                "status".to_owned(),
                self.lookup("status")?.expect("status exists"),
            ),
            (
                "summary.json".to_owned(),
                self.lookup("summary.json")?.expect("summary exists"),
            ),
            (
                "events.jsonl".to_owned(),
                self.lookup("events.jsonl")?.expect("events exists"),
            ),
            (
                "turns".to_owned(),
                self.lookup("turns")?.expect("turns exists"),
            ),
        ])
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        Ok(match name {
            "status" => Some(Entry::View(Arc::new(ReadOnlySessionFile {
                session_id: self.session_id.clone(),
                target_slug: self.target_slug.clone(),
                readers: Arc::clone(&self.readers),
                kind: SessionFileKind::Status,
            }))),
            "summary.json" => Some(Entry::View(Arc::new(ReadOnlySessionFile {
                session_id: self.session_id.clone(),
                target_slug: self.target_slug.clone(),
                readers: Arc::clone(&self.readers),
                kind: SessionFileKind::Summary,
            }))),
            "events.jsonl" => Some(Entry::View(Arc::new(ReadOnlySessionFile {
                session_id: self.session_id.clone(),
                target_slug: self.target_slug.clone(),
                readers: Arc::clone(&self.readers),
                kind: SessionFileKind::Events,
            }))),
            "turns" => Some(Entry::Directory(Arc::new(ReadOnlyTurnsDir {
                session_id: self.session_id.clone(),
                readers: Arc::clone(&self.readers),
            }))),
            _ => None,
        })
    }
}

#[derive(Clone, Copy)]
enum SessionFileKind {
    Status,
    Summary,
    Events,
}

struct ReadOnlySessionFile {
    session_id: String,
    target_slug: String,
    readers: Arc<SharedReaders>,
    kind: SessionFileKind,
}

impl View for ReadOnlySessionFile {
    fn read(&self) -> io::Result<Vec<u8>> {
        self.readers.read(|dispatch| {
            let projection = Projection::new(dispatch);
            match self.kind {
                SessionFileKind::Status => {
                    let status =
                        crate::runtime_services::session_status(dispatch, &self.session_id, None)
                            .map_err(io::Error::other)?;
                    Ok(format!("{status}\n").into_bytes())
                }
                SessionFileKind::Summary => {
                    let turns = projection
                        .turns(&self.session_id)
                        .map_err(io::Error::other)?;
                    let status =
                        crate::runtime_services::session_status(dispatch, &self.session_id, None)
                            .map_err(io::Error::other)?;
                    let mut summaries = Vec::with_capacity(turns.len());
                    for (idx, item) in turns.iter().enumerate() {
                        let number = u64::try_from(idx).unwrap_or(u64::MAX).saturating_add(1);
                        let input = projection.turn_input(item).map_err(io::Error::other)?;
                        let run_id = projection.turn_run(item).map_err(io::Error::other)?;
                        let run_events = match &run_id {
                            Some(run) => projection.run_events(run).map_err(io::Error::other)?,
                            None => Vec::new(),
                        };
                        let answer = crate::projection::completed_answer(&run_events)
                            .ok()
                            .flatten()
                            .map(str::to_owned);
                        let commands = run_events
                            .iter()
                            .filter(|event| {
                                event.event_type == "agent.tool.call"
                                    || event.event_type == "agent.command.started"
                            })
                            .count();
                        summaries.push(json!({
                            "turn": number,
                            "status": item.status(),
                            "input": input,
                            "answer": answer,
                            "run_id": run_id,
                            "commands": commands,
                        }));
                    }
                    document(&json!({
                        "session_id": self.session_id,
                        "agent": self.target_slug,
                        "status": status,
                        "turns": summaries,
                    }))
                }
                SessionFileKind::Events => {
                    let events = projection
                        .session_events(&self.session_id)
                        .map_err(io::Error::other)?;
                    encode_events_jsonl(&events)
                }
            }
        })
    }
}

struct ReadOnlyTurnsDir {
    session_id: String,
    readers: Arc<SharedReaders>,
}

impl Listing for ReadOnlyTurnsDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let count = self.readers.read(|dispatch| {
            Ok(Projection::new(dispatch)
                .turns(&self.session_id)
                .map_err(io::Error::other)?
                .len())
        })?;
        Ok((1..=count)
            .map(|n| {
                let number = u64::try_from(n).unwrap_or(u64::MAX);
                (
                    number.to_string(),
                    Entry::Directory(Arc::new(ReadOnlyTurnDir {
                        session_id: self.session_id.clone(),
                        number,
                        readers: Arc::clone(&self.readers),
                    })),
                )
            })
            .collect())
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let Ok(number) = name.parse::<u64>() else {
            return Ok(None);
        };
        if number == 0 {
            return Ok(None);
        }
        let exists = self.readers.read(|dispatch| {
            Ok(Projection::new(dispatch)
                .turn(&self.session_id, number)
                .map_err(io::Error::other)?
                .is_some())
        })?;
        if !exists {
            return Ok(None);
        }
        Ok(Some(Entry::Directory(Arc::new(ReadOnlyTurnDir {
            session_id: self.session_id.clone(),
            number,
            readers: Arc::clone(&self.readers),
        }))))
    }
}

struct ReadOnlyTurnDir {
    session_id: String,
    number: u64,
    readers: Arc<SharedReaders>,
}

impl Listing for ReadOnlyTurnDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(["input", "answer", "status", "events.jsonl"]
            .into_iter()
            .map(|name| {
                (
                    name.to_owned(),
                    self.lookup(name).ok().flatten().expect("turn file exists"),
                )
            })
            .collect())
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let kind = match name {
            "input" => TurnFileKind::Input,
            "answer" => TurnFileKind::Answer,
            "status" => TurnFileKind::Status,
            "events.jsonl" => TurnFileKind::Events,
            _ => return Ok(None),
        };
        Ok(Some(Entry::View(Arc::new(ReadOnlyTurnFile {
            session_id: self.session_id.clone(),
            number: self.number,
            readers: Arc::clone(&self.readers),
            kind,
        }))))
    }
}

#[derive(Clone, Copy)]
enum TurnFileKind {
    Input,
    Answer,
    Status,
    Events,
}

struct ReadOnlyTurnFile {
    session_id: String,
    number: u64,
    readers: Arc<SharedReaders>,
    kind: TurnFileKind,
}

impl View for ReadOnlyTurnFile {
    fn read(&self) -> io::Result<Vec<u8>> {
        self.readers.read(|dispatch| {
            let projection = Projection::new(dispatch);
            let Some(item) = projection
                .turn(&self.session_id, self.number)
                .map_err(io::Error::other)?
            else {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            };
            match self.kind {
                TurnFileKind::Input => {
                    let input = projection.turn_input(&item).map_err(io::Error::other)?;
                    Ok(format!("{input}\n").into_bytes())
                }
                TurnFileKind::Status => {
                    let status = serde_json::to_value(item.status()).map_err(io::Error::other)?;
                    let label = status.as_str().unwrap_or("unknown");
                    Ok(format!("{label}\n").into_bytes())
                }
                TurnFileKind::Answer => {
                    let Some(run_id) = projection.turn_run(&item).map_err(io::Error::other)? else {
                        return Ok(Vec::new());
                    };
                    let events = projection.run_events(&run_id).map_err(io::Error::other)?;
                    let answer = crate::projection::completed_answer(&events)
                        .ok()
                        .flatten()
                        .unwrap_or("");
                    if answer.is_empty() {
                        Ok(Vec::new())
                    } else {
                        Ok(format!("{answer}\n").into_bytes())
                    }
                }
                TurnFileKind::Events => {
                    let Some(run_id) = projection.turn_run(&item).map_err(io::Error::other)? else {
                        return Ok(Vec::new());
                    };
                    let events = projection.run_events(&run_id).map_err(io::Error::other)?;
                    encode_events_jsonl(&events)
                }
            }
        })
    }
}

fn encode_events_jsonl(events: &[ansi_journal::Event]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    for event in events {
        let line = serde_json::to_vec(&json!({
            "cursor": event.cursor,
            "event_type": event.event_type,
            "run_id": event.run_id,
            "timestamp_ms": event.timestamp_ms,
            "payload": event.payload,
        }))
        .map_err(io::Error::other)?;
        out.extend_from_slice(&line);
        out.push(b'\n');
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Validated AGENT.md mount: /agents/<slug>/AGENT.md
// ---------------------------------------------------------------------------

struct AgentMdFile {
    agents_dir: PathBuf,
    slug: String,
}

impl AgentMdFile {
    fn existing_path(&self) -> io::Result<Option<PathBuf>> {
        let dir_file = self.agents_dir.join(&self.slug).join("AGENT.md");
        if let Ok(meta) = fs::symlink_metadata(&dir_file) {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "refusing to access symlinked AGENT.md",
                ));
            }
            if meta.is_file() {
                return Ok(Some(dir_file));
            }
        }
        let flat_file = self.agents_dir.join(format!("{}.md", self.slug));
        if let Ok(meta) = fs::symlink_metadata(&flat_file) {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "refusing to access symlinked agent file",
                ));
            }
            if meta.is_file() {
                return Ok(Some(flat_file));
            }
        }
        Ok(None)
    }

    fn read_bytes(&self) -> io::Result<Vec<u8>> {
        if let Some(path) = self.existing_path()? {
            return fs::read(&path);
        }
        if self.slug == "default" {
            return Ok(b"---\n---\n".to_vec());
        }
        Err(io::Error::from(io::ErrorKind::NotFound))
    }
}

impl View for AgentMdFile {
    fn read(&self) -> io::Result<Vec<u8>> {
        self.read_bytes()
    }
}

impl MutableFile for AgentMdFile {
    fn read(&self) -> io::Result<Vec<u8>> {
        self.read_bytes()
    }

    fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() > MAX_AGENT_FILE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "AGENT.md exceeds maximum size",
            ));
        }
        let new_spec = parse_agent(&self.slug, bytes).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid AGENT.md for {:?}: {error}", self.slug),
            )
        })?;
        if let Some((unknown_key, _)) = new_spec.extensions.iter().next() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown AGENT.md frontmatter key {unknown_key:?}"),
            ));
        }
        if let Some(existing_path) = self.existing_path()? {
            let existing_bytes = fs::read(&existing_path)?;
            let existing_spec = parse_agent(&self.slug, &existing_bytes).map_err(|error| {
                io::Error::other(format!("existing AGENT.md is invalid: {error}"))
            })?;
            check_no_escalation(&existing_spec, &new_spec)?;
            atomic_write(&existing_path, bytes, 0o644)
        } else {
            let default_spec = parse_agent(&self.slug, b"---\n---\n").map_err(io::Error::other)?;
            check_no_escalation(&default_spec, &new_spec)?;
            let dir_path = self.agents_dir.join(&self.slug);
            fs::create_dir_all(&dir_path)?;
            atomic_write(&dir_path.join("AGENT.md"), bytes, 0o644)
        }
    }
}

/// Rejects any modification to security-sensitive capability boundaries in a
/// target agent's `AGENT.md`, preventing a writer from escalating privileges.
fn check_no_escalation(existing: &AgentSpec, updated: &AgentSpec) -> io::Result<()> {
    let denied = |field: &str| {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "cannot modify protected frontmatter field {field:?} on agent {:?}",
                existing.slug
            ),
        ))
    };
    if existing.mounts != updated.mounts {
        return denied("mounts");
    }
    if existing.plugins != updated.plugins {
        return denied("plugins");
    }
    if existing.executor != updated.executor {
        return denied("executor");
    }
    if existing.runner != updated.runner {
        return denied("runner");
    }
    if existing.base_dir != updated.base_dir {
        return denied("base_dir");
    }
    if existing.schedules != updated.schedules {
        return denied("schedules");
    }
    if existing.subscribes != updated.subscribes {
        return denied("subscribes");
    }
    if existing.publishes != updated.publishes {
        return denied("publishes");
    }
    if existing.extends != updated.extends {
        return denied("extends");
    }
    if existing.skills != updated.skills || existing.skills_inherit != updated.skills_inherit {
        return denied("skills");
    }
    if existing.model != updated.model {
        return denied("model");
    }
    if existing.jobs != updated.jobs {
        return denied("jobs");
    }
    if existing.locks != updated.locks {
        return denied("locks");
    }
    if existing.output != updated.output {
        return denied("output");
    }
    if !existing.enabled && updated.enabled {
        return denied("enabled");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Scoped asset directories: /agents/<slug>/{bin,hooks,skills}
// ---------------------------------------------------------------------------

struct ScopedAssetDir {
    agents_dir: PathBuf,
    slug: String,
    subdir: PathBuf,
    writable: bool,
    allow_subdirs: bool,
    default_exec: bool,
    /// True at `<slug>/skills` root so children directories know their skill name.
    skill_root: bool,
    /// Set when inside `<slug>/skills/<skill_name>` (or nested below it).
    skill_name: Option<String>,
}

impl ScopedAssetDir {
    fn dir_path(&self) -> PathBuf {
        self.agents_dir.join(&self.slug).join(&self.subdir)
    }

    fn ensure_writable_dir(&self) -> io::Result<PathBuf> {
        if !self.writable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "mount is read-only",
            ));
        }
        promote_flat_agent_if_needed(&self.agents_dir, &self.slug)?;
        let path = self.dir_path();
        fs::create_dir_all(&path)?;
        Ok(path)
    }

    fn validate_child_name(name: &str) -> io::Result<()> {
        if name.is_empty()
            || name.len() > 128
            || name == "."
            || name == ".."
            || name.starts_with('.')
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid entry name {name:?}"),
            ));
        }
        Ok(())
    }

    fn child_entry(&self, name: &str, path: PathBuf, meta: &fs::Metadata) -> Option<Entry> {
        if meta.file_type().is_symlink() {
            return None;
        }
        if meta.is_dir() {
            if !self.allow_subdirs {
                return None;
            }
            let child_skill_name = if self.skill_root {
                Some(name.to_owned())
            } else {
                self.skill_name.clone()
            };
            let child_default_exec = self.default_exec
                || (self.skill_name.is_some() && !self.skill_root && name == "bin");
            let sub = Arc::new(ScopedAssetDir {
                agents_dir: self.agents_dir.clone(),
                slug: self.slug.clone(),
                subdir: self.subdir.join(name),
                writable: self.writable,
                allow_subdirs: true,
                default_exec: child_default_exec,
                skill_root: false,
                skill_name: child_skill_name,
            });
            return Some(if self.writable {
                Entry::MutableDirectory(sub)
            } else {
                Entry::Directory(sub)
            });
        }
        if meta.is_file() {
            let validate_skill = self.validate_skill_name_for(name);
            let file = Arc::new(ScopedAssetFile {
                path,
                default_mode: if self.default_exec { 0o755 } else { 0o644 },
                validate_skill,
            });
            return Some(if self.writable {
                Entry::MutableFile(file)
            } else {
                Entry::View(file)
            });
        }
        None
    }

    fn validate_skill_name_for(&self, file_name: &str) -> Option<String> {
        if file_name == "SKILL.md"
            && let Some(skill) = &self.skill_name
            && self.subdir == Path::new("skills").join(skill)
        {
            return Some(skill.clone());
        }
        None
    }
}

impl Listing for ScopedAssetDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let root = self.dir_path();
        let read_dir = match fs::read_dir(&root) {
            Ok(rd) => rd,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut out = Vec::new();
        for item in read_dir {
            let item = item?;
            let Some(name) = item.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if Self::validate_child_name(&name).is_err() {
                continue;
            }
            let path = item.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if let Some(entry) = self.child_entry(&name, path, &meta) {
                out.push((name, entry));
            }
        }
        out.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(out)
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        if Self::validate_child_name(name).is_err() {
            return Ok(None);
        }
        let path = self.dir_path().join(name);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(self.child_entry(name, path, &meta))
    }
}

impl MutableDirectory for ScopedAssetDir {
    fn create_file(&self, name: &str, mode: u32) -> io::Result<Arc<dyn MutableFile>> {
        Self::validate_child_name(name)?;
        if self.skill_root {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "skills/ holds per-skill directories (<skill>/SKILL.md), not top-level files",
            ));
        }
        let dir = self.ensure_writable_dir()?;
        let path = dir.join(name);
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "refusing to overwrite symlink",
                ));
            }
            if meta.is_dir() {
                return Err(io::Error::from(io::ErrorKind::IsADirectory));
            }
        }
        let file_mode = if self.default_exec {
            0o755
        } else if mode != 0 {
            mode & 0o777
        } else {
            0o644
        };
        let validate_skill = self.validate_skill_name_for(name);
        // Do not pre-write an invalid empty SKILL.md on create; the first
        // validated write commits it atomically. For regular files, create now.
        if validate_skill.is_none() {
            atomic_write(&path, &[], file_mode)?;
        }
        Ok(Arc::new(ScopedAssetFile {
            path,
            default_mode: file_mode,
            validate_skill,
        }))
    }

    fn create_dir(&self, name: &str) -> io::Result<Arc<dyn MutableDirectory>> {
        Self::validate_child_name(name)?;
        if !self.allow_subdirs {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "subdirectories are not allowed in this mount",
            ));
        }
        let dir = self.ensure_writable_dir()?;
        let path = dir.join(name);
        fs::create_dir(&path)?;
        let child_skill_name = if self.skill_root {
            Some(name.to_owned())
        } else {
            self.skill_name.clone()
        };
        let child_default_exec =
            self.default_exec || (self.skill_name.is_some() && !self.skill_root && name == "bin");
        Ok(Arc::new(ScopedAssetDir {
            agents_dir: self.agents_dir.clone(),
            slug: self.slug.clone(),
            subdir: self.subdir.join(name),
            writable: true,
            allow_subdirs: true,
            default_exec: child_default_exec,
            skill_root: false,
            skill_name: child_skill_name,
        }))
    }

    fn unlink(&self, name: &str, is_dir: bool) -> io::Result<()> {
        Self::validate_child_name(name)?;
        if !self.writable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "mount is read-only",
            ));
        }
        let path = self.dir_path().join(name);
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to unlink symlink",
            ));
        }
        if is_dir {
            fs::remove_dir(&path)
        } else {
            fs::remove_file(&path)
        }
    }
}

struct ScopedAssetFile {
    path: PathBuf,
    default_mode: u32,
    validate_skill: Option<String>,
}

impl View for ScopedAssetFile {
    fn read(&self) -> io::Result<Vec<u8>> {
        match fs::read(&self.path) {
            Ok(bytes) => Ok(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }
}

impl MutableFile for ScopedAssetFile {
    fn read(&self) -> io::Result<Vec<u8>> {
        View::read(self)
    }

    fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() > MAX_AGENT_FILE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "asset file exceeds maximum size",
            ));
        }
        if let Some(skill_name) = &self.validate_skill {
            parse_skill(skill_name, bytes).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid SKILL.md for {skill_name:?}: {error}"),
                )
            })?;
        }
        let mode = self.mode();
        atomic_write(&self.path, bytes, mode)
    }

    fn mode(&self) -> u32 {
        fs::symlink_metadata(&self.path)
            .map(|meta| meta.permissions().mode() & 0o777)
            .unwrap_or(self.default_mode)
    }

    fn set_mode(&self, mode: u32) -> io::Result<()> {
        if !self.path.exists() {
            return Ok(());
        }
        let effective = if self.default_mode & 0o100 != 0 {
            (mode & 0o777) | 0o100
        } else {
            mode & 0o777
        };
        fs::set_permissions(&self.path, fs::Permissions::from_mode(effective))
    }
}

/// Migrates a single-file `agents/<slug>.md` to `agents/<slug>/AGENT.md` when
/// creating directory-backed assets (`bin/`, `hooks/`, `skills/`) so the
/// project never holds both forms at once.
fn promote_flat_agent_if_needed(agents_dir: &Path, slug: &str) -> io::Result<()> {
    let flat = agents_dir.join(format!("{slug}.md"));
    let dir = agents_dir.join(slug);
    let dir_manifest = dir.join("AGENT.md");
    if flat.is_file() && !dir_manifest.exists() {
        fs::create_dir_all(&dir)?;
        fs::rename(&flat, &dir_manifest)?;
    }
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    crate::fs_util::atomic_write(path, bytes, mode, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ansi_dispatch::Dispatch;

    #[test]
    fn agent_md_write_validates_syntax_and_blocks_privilege_escalation() {
        let dir = tempfile::tempdir().unwrap();
        let agents_dir = dir.path().join("agents");
        fs::create_dir_all(agents_dir.join("coder")).unwrap();
        let original =
            b"---\ndescription: Writes code.\nplugins:\n  github: [read]\n---\nWrite clean code.\n";
        fs::write(agents_dir.join("coder/AGENT.md"), original).unwrap();

        let file = AgentMdFile {
            agents_dir: agents_dir.clone(),
            slug: "coder".to_owned(),
        };
        assert_eq!(MutableFile::read(&file).unwrap(), original);

        // Valid edit to instructions + safe tuning knobs succeeds.
        let updated = b"---\ndescription: Writes clean Rust.\nplugins:\n  github: [read]\nlimits:\n  steps: 40\n---\nRun cargo test before finishing.\n";
        file.write_all(updated).unwrap();
        assert_eq!(
            fs::read(agents_dir.join("coder/AGENT.md")).unwrap(),
            updated
        );

        // Invalid YAML is rejected without clobbering disk.
        let err = file.write_all(b"---\nlimits: [broken\n---\n").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            fs::read(agents_dir.join("coder/AGENT.md")).unwrap(),
            updated
        );

        // Escalating plugins is rejected with PermissionDenied.
        let escalated_plugins =
            b"---\ndescription: Writes clean Rust.\nplugins:\n  github: [read, write]\n---\nHi.\n";
        let err = file.write_all(escalated_plugins).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        // Adding mounts is rejected with PermissionDenied.
        let escalated_mounts = b"---\ndescription: Writes clean Rust.\nplugins:\n  github: [read]\nmounts:\n  - /agents/admin/AGENT.md: rw\n---\nHi.\n";
        let err = file.write_all(escalated_mounts).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        // Modifying skills, model, jobs, locks, or output is also rejected.
        for escalated in [
            b"---\ndescription: Writes clean Rust.\nplugins:\n  github: [read]\nskills: [extra]\n---\nHi.\n".as_slice(),
            b"---\ndescription: Writes clean Rust.\nplugins:\n  github: [read]\nmodel: other\n---\nHi.\n".as_slice(),
            b"---\ndescription: Writes clean Rust.\nplugins:\n  github: [read]\njobs:\n  max_depth: 5\n---\nHi.\n".as_slice(),
            b"---\ndescription: Writes clean Rust.\nplugins:\n  github: [read]\nlocks: [deploy]\n---\nHi.\n".as_slice(),
        ] {
            let err = file.write_all(escalated).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn scoped_bin_promotes_flat_agent_and_enforces_executable_flat_layout() {
        let dir = tempfile::tempdir().unwrap();
        let agents_dir = dir.path().join("agents");
        fs::create_dir_all(&agents_dir).unwrap();
        fs::write(agents_dir.join("coder.md"), "---\n---\nCode.\n").unwrap();

        let bin = ScopedAssetDir {
            agents_dir: agents_dir.clone(),
            slug: "coder".to_owned(),
            subdir: PathBuf::from("bin"),
            writable: true,
            allow_subdirs: false,
            default_exec: true,
            skill_root: false,
            skill_name: None,
        };
        let helper = bin.create_file("check", 0o644).unwrap();
        helper.write_all(b"#!/bin/sh\necho ok\n").unwrap();

        // Single-file coder.md promoted to coder/AGENT.md cleanly.
        assert!(!agents_dir.join("coder.md").exists());
        assert!(agents_dir.join("coder/AGENT.md").is_file());
        let helper_path = agents_dir.join("coder/bin/check");
        assert!(helper_path.is_file());
        assert_eq!(
            fs::metadata(&helper_path).unwrap().permissions().mode() & 0o111,
            0o111
        );

        // Subdirectories and dotfiles rejected in bin/.
        assert!(bin.create_dir("nested").is_err());
        assert!(bin.create_file(".hidden", 0o755).is_err());
        assert!(bin.create_file("../escape", 0o755).is_err());

        bin.unlink("check", false).unwrap();
        assert!(!helper_path.exists());
    }

    #[test]
    fn scoped_skills_validates_skill_md_on_write() {
        let dir = tempfile::tempdir().unwrap();
        let agents_dir = dir.path().join("agents");
        fs::create_dir_all(agents_dir.join("coder")).unwrap();
        fs::write(agents_dir.join("coder/AGENT.md"), "---\n---\nCode.\n").unwrap();

        let skills = ScopedAssetDir {
            agents_dir: agents_dir.clone(),
            slug: "coder".to_owned(),
            subdir: PathBuf::from("skills"),
            writable: true,
            allow_subdirs: true,
            default_exec: false,
            skill_root: true,
            skill_name: None,
        };
        assert!(skills.create_file("loose.md", 0o644).is_err());

        let skill_dir = skills.create_dir("lint").unwrap();
        let skill_md = skill_dir.create_file("SKILL.md", 0o644).unwrap();
        // Missing description is rejected.
        assert_eq!(
            skill_md
                .write_all(b"---\nname: lint\n---\n")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(!agents_dir.join("coder/skills/lint/SKILL.md").exists());

        skill_md
            .write_all(b"---\nname: lint\ndescription: Runs linter.\n---\nRun clippy.\n")
            .unwrap();
        assert!(agents_dir.join("coder/skills/lint/SKILL.md").is_file());
    }

    #[test]
    fn target_sessions_dir_lists_only_target_agents_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ansi.sqlite");
        let dispatch = Dispatch::open(&db).unwrap();
        drop(dispatch);

        let readers = Arc::new(SharedReaders::new(db));
        let sessions = TargetSessionsDir {
            target_slug: "coder".to_owned(),
            readers,
        };
        let entries = sessions.entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "index.json");
        let Entry::View(index) = &entries[0].1 else {
            panic!("expected view");
        };
        let parsed: Value = serde_json::from_slice(&index.read().unwrap()).unwrap();
        assert_eq!(parsed, json!([]));
    }
}
