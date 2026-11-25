//! The commit engine: plan, validate, apply.
//!
//! Three decisions shape this module. Each one exists for a reason we
//! can name.
//!
//! **The commit path does not walk the base.** A changeset names every
//! path it touches. We probe exactly those paths and no others. Commit
//! cost is O(touched) by construction, not by cache luck. A commit
//! that changes one file in a 100 GB tree stats one file.
//!
//! **All heavy work happens before any lock.** We compute changesets,
//! probe the base, plan every action, and produce every merged byte
//! first. Then we take the write-set locks and only re-check that the
//! probed paths did not move. If they moved, we release and plan
//! again. The lock window holds validation and fsync, nothing else.
//! This is the Kung–Robinson phase split. Short windows are what let
//! many agents commit at once.
//!
//! **One WAL can carry many changesets.** A train plans N changesets
//! into one action list and lands them under one journal. A train
//! pays each durability barrier once for the whole batch rather than
//! once per member. Content fsyncs stay one per new file — that part
//! is the durability contract itself.
//!
//! Correctness invariants, unchanged from day one: every destructive
//! action re-checks its pre-image hash before the base moves; a
//! conflict means nothing was applied; recovery rolls back before the
//! persisted commit phase and rolls forward after it; displaced bytes
//! stay recoverable.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fs4::FileExt;
use serde::{Deserialize, Serialize};

use crate::changeset::{Changeset, Op};
use crate::error::{Error, IoCtx, Result};
use crate::lock;
use crate::manifest::{hash_bytes, hash_file, Kind, Manifest, StatCache};
use crate::merge::{three_way, MergeOutcome};
use crate::paths::join_confined as join;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnConflict {
    /// Any drift on a touched path stops the commit (default).
    Fail,
    /// diff3 text merges; unresolved or binary conflicts stop it.
    ThreeWay,
    /// Staged content wins over drifted base content.
    Ours,
    /// Drifted base content wins; those ops are skipped.
    Theirs,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CommitReport {
    pub applied: usize,
    pub merged: usize,
    pub forced_ours: usize,
    pub skipped_theirs: usize,
    pub noop: usize,
    /// Where overwritten/deleted base content was retained (relative to
    /// the state dir) — displaced bytes stay recoverable; prune with
    /// `stage gc`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub displaced: Option<String>,
}

// ---------------------------------------------------------------------
// Content sources
// ---------------------------------------------------------------------

/// Where a changeset's bytes live. A stage reads from its work and
/// orig trees. A pack reads from its blob store. The planner does not
/// care which; this is what lets one engine serve local commits,
/// previews, pack applies, and trains.
pub(crate) enum SourceChange {
    Retry,
    Reject(Error),
}

pub(crate) trait Sources {
    /// The member's proposed content for `rel` ("ours").
    fn ours_bytes(&self, rel: &str, kind: Kind) -> Result<Option<Vec<u8>>>;
    /// A real file that already holds "ours", when one exists. This
    /// enables the planner to freeze it with a same-filesystem reflink.
    fn ours_file(&self, rel: &str) -> Option<PathBuf>;
    /// The member's ancestor content for `rel` ("the past"). diff3
    /// needs this when the base drifted.
    fn ancestor_bytes(&self, rel: &str, kind: Kind) -> Result<Option<Vec<u8>>>;
    fn source_change(&self, rel: &str) -> SourceChange;
}

pub(crate) struct PlanInput<'a> {
    pub cs: &'a Changeset,
    pub src: &'a dyn Sources,
}

// ---------------------------------------------------------------------
// Probing: the base at exactly the touched paths
// ---------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Probed {
    pub kind: Kind,
    pub hash: String,
    pub mode: u32,
    pub size: u64,
    pub mtime: (u64, u32),
}

/// What the base holds at one path, right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BaseState {
    Absent,
    Present(Probed),
    /// A directory where the changeset expects a file is structural
    /// drift. No merge policy can resolve structure, so this state
    /// conflicts under every policy.
    Dir,
}

pub(crate) type BaseView = BTreeMap<String, BaseState>;

fn stat_mtime(md: &fs::Metadata) -> (u64, u32) {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0))
}

fn probe_one(base: &Path, rel: &str, cache: Option<&StatCache>) -> Result<BaseState> {
    let p = join(base, rel)?;
    let md = match fs::symlink_metadata(&p) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BaseState::Absent),
        Err(e) => return Err(Error::io(&p, e)),
    };
    let ft = md.file_type();
    if ft.is_dir() {
        return Ok(BaseState::Dir);
    }
    let mode = md.permissions().mode() & 0o7777;
    let size = md.len();
    let mtime = stat_mtime(&md);
    if ft.is_symlink() {
        let target = fs::read_link(&p).ctx(&p)?;
        let hash = hash_bytes(target.to_string_lossy().as_bytes());
        return Ok(BaseState::Present(Probed {
            kind: Kind::Symlink,
            hash,
            mode,
            size,
            mtime,
        }));
    }
    // The stat cache lets us skip the read when size and mtime match a
    // known pairing. This is git's bargain: a writer that keeps both
    // identical inside the window can slip past. Any mtime tick forces
    // a real hash.
    let hash = match cache.and_then(|c| c.get(rel)) {
        Some((csize, cmtime, chash)) if *csize == size && *cmtime == mtime => chash.clone(),
        _ => hash_file(&p)?,
    };
    Ok(BaseState::Present(Probed {
        kind: Kind::File,
        hash,
        mode,
        size,
        mtime,
    }))
}

/// Probe the base at each of `rels`. This replaces the old full-tree
/// snapshot in the commit path.
pub(crate) fn probe(
    base: &Path,
    rels: &BTreeSet<String>,
    cache: Option<&StatCache>,
) -> Result<BaseView> {
    let mut view = BaseView::new();
    for rel in rels {
        view.insert(rel.clone(), probe_one(base, rel, cache)?);
    }
    Ok(view)
}

/// The shared cache = one JSON map plus an append-only sidecar log.
/// Readers fold the log over the map. Writers append one line per
/// changed file and never lock, so cache freshness costs a commit
/// O(touched), not O(cache). Malformed or torn tail lines are
/// skipped: the cache is advisory, a lost line is one future rehash.
pub(crate) fn load_cache(state: &Path) -> StatCache {
    let mut map: StatCache = fs::read(state.join("base_statcache.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    if let Ok(log) = fs::read_to_string(state.join("statcache.log")) {
        for line in log.lines() {
            let mut it = line.split('\t');
            match it.next() {
                Some("-") => {
                    if let Some(rel) = it.next() {
                        map.remove(rel);
                    }
                }
                Some(rel) => {
                    if let (Some(sz), Some(sec), Some(ns), Some(h)) =
                        (it.next(), it.next(), it.next(), it.next())
                    {
                        if let (Ok(sz), Ok(sec), Ok(ns)) = (sz.parse(), sec.parse(), ns.parse()) {
                            map.insert(rel.to_string(), (sz, (sec, ns), h.to_string()));
                        }
                    }
                }
                None => {}
            }
        }
    }
    map
}

/// Build a view from a manifest we already trust (the preview path
/// snapshots its private clone and reuses those hashes).
pub(crate) fn view_from_manifest(m: &Manifest, rels: &BTreeSet<String>) -> BaseView {
    let mut view = BaseView::new();
    for rel in rels {
        let st = match m.get(rel) {
            None => BaseState::Absent,
            Some(e) => BaseState::Present(Probed {
                kind: e.kind,
                hash: e.hash.clone(),
                mode: e.mode,
                size: e.size,
                mtime: e.mtime,
            }),
        };
        view.insert(rel.clone(), st);
    }
    view
}

// ---------------------------------------------------------------------
// Plan
// ---------------------------------------------------------------------

pub(crate) enum Source {
    /// Bytes produced by a merge, or a symlink target string.
    Bytes(Vec<u8>),
    /// A plan-owned file whose hash was verified after it was frozen.
    /// Apply never follows a mutable stage or pack path.
    FrozenFile(PathBuf),
}

pub(crate) enum Action {
    Put {
        kind: Kind,
        source: Source,
        mode: u32,
        hash: String,
    },
    Delete,
    SetMode {
        mode: u32,
        pre_mode: u32,
    },
}

/// Everything the lock window needs, computed before the lock.
pub(crate) struct Prepared {
    /// One final action per path. Members of a train compose here: a
    /// later member's write to the same path replaces the earlier
    /// action, and the WAL backs up the original base state once.
    pub actions: BTreeMap<String, Action>,
    pub report: CommitReport,
    /// The base state each path was planned against, first touch
    /// only. Revalidation checks the live base against exactly this.
    pub base_expect: BTreeMap<String, BaseState>,
    pub write_set: BTreeSet<String>,
    _sources: tempfile::TempDir,
}

pub(crate) enum Planned {
    Ready(Prepared),
    /// The base changed under us between probe and plan (we verify
    /// every base read against its probed hash). Not a conflict: the
    /// caller re-probes and plans again.
    BaseMoved(String),
    /// A mutable stage source changed between changeset capture and
    /// freezing. The caller retries that member with an exact manifest.
    SourceMoved {
        member: usize,
        path: String,
    },
}

/// Overlay: the virtual future base a train builds member by member.
/// Later members see earlier members' writes as "theirs".
enum OverVal {
    Bytes(Vec<u8>),
    File(PathBuf),
    Base,
}
struct Over {
    kind: Kind,
    hash: String,
    mode: u32,
    val: OverVal,
}
type Overlay = BTreeMap<String, Option<Over>>; // None = deleted

/// Decompose renames so planning reasons only about add, modify,
/// remove, and chmod. A rename is a remove plus an add with the same
/// content hash.
fn flatten(ops: &[Op]) -> Vec<Op> {
    let mut out = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            Op::Rename {
                from,
                to,
                kind,
                hash,
                pre_mode,
                mode,
                size,
            } => {
                out.push(Op::Remove {
                    path: from.clone(),
                    pre_kind: *kind,
                    pre_hash: hash.clone(),
                    pre_mode: *pre_mode,
                });
                out.push(Op::Add {
                    path: to.clone(),
                    kind: *kind,
                    hash: hash.clone(),
                    mode: *mode,
                    size: *size,
                });
            }
            other => out.push(other.clone()),
        }
    }
    out
}

/// The union of every path the inputs will touch or assert. Computed
/// before any lock: this set IS the lock scope.
pub(crate) fn write_set_of(inputs: &[PlanInput<'_>]) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    for input in inputs {
        for op in flatten(&input.cs.ops) {
            for p in op.touched() {
                set.insert(p.to_string());
            }
        }
        for a in &input.cs.asserts {
            set.insert(a.path.clone());
        }
    }
    set
}

/// Read base bytes for a merge and verify them against the probed
/// hash. A mismatch means a racing writer moved the file after our
/// probe. We report movement instead of merging torn bytes.
fn read_base_verified(base: &Path, rel: &str, kind: Kind, want: &str) -> Result<Option<Vec<u8>>> {
    let p = join(base, rel)?;
    let bytes = match kind {
        Kind::File => fs::read(&p).ctx(&p)?,
        Kind::Symlink => fs::read_link(&p)
            .ctx(&p)?
            .to_string_lossy()
            .into_owned()
            .into_bytes(),
    };
    if hash_bytes(&bytes) != want {
        return Ok(None);
    }
    Ok(Some(bytes))
}

/// The state one member sees at `rel`: earlier members' overlay first,
/// the probed base second.
enum Eff<'a> {
    Absent,
    Dir,
    Base(&'a Probed),
    Over(&'a Over),
}

fn effective<'a>(overlay: &'a Overlay, view: &'a BaseView, rel: &str) -> Eff<'a> {
    if let Some(entry) = overlay.get(rel) {
        return match entry {
            None => Eff::Absent,
            Some(o) => Eff::Over(o),
        };
    }
    match view.get(rel) {
        None | Some(BaseState::Absent) => Eff::Absent,
        Some(BaseState::Dir) => Eff::Dir,
        Some(BaseState::Present(p)) => Eff::Base(p),
    }
}

fn eff_identity(e: &Eff<'_>) -> Option<(String, Kind, u32)> {
    match e {
        Eff::Absent | Eff::Dir => None,
        Eff::Base(p) => Some((p.hash.clone(), p.kind, p.mode)),
        Eff::Over(o) => Some((o.hash.clone(), o.kind, o.mode)),
    }
}

#[allow(clippy::too_many_lines)]
pub(crate) fn plan_for(
    inputs: &[PlanInput<'_>],
    view: &BaseView,
    base: &Path,
    freeze_root: &Path,
    policy: OnConflict,
) -> Result<Planned> {
    let sources = tempfile::Builder::new()
        .prefix("prepared-")
        .tempdir_in(freeze_root)
        .ctx(freeze_root)?;
    let mut next_source = 0usize;
    let mut actions: BTreeMap<String, Action> = BTreeMap::new();
    let mut overlay: Overlay = Overlay::new();
    let mut base_expect: BTreeMap<String, BaseState> = BTreeMap::new();
    let mut report = CommitReport::default();
    let mut conflicts: Vec<String> = Vec::new();

    // Record what the base held the first time any member consults a
    // path. Revalidation freezes exactly these facts under the lock.
    let touch_base = |rel: &str, base_expect: &mut BTreeMap<String, BaseState>| {
        if !base_expect.contains_key(rel) {
            let st = view.get(rel).cloned().unwrap_or(BaseState::Absent);
            base_expect.insert(rel.to_string(), st);
        }
    };

    // Bytes of the effective "theirs" for a merge. Overlay content is
    // already in memory or in a private tree; base content is read
    // and hash-verified.
    let theirs_bytes = |e: &Eff<'_>, rel: &str| -> Result<Option<Vec<u8>>> {
        match e {
            Eff::Absent | Eff::Dir => Ok(None),
            Eff::Base(p) => read_base_verified(base, rel, p.kind, &p.hash),
            Eff::Over(o) => match &o.val {
                OverVal::Bytes(b) => Ok(Some(b.clone())),
                OverVal::File(p) => {
                    let bytes = fs::read(p).ctx(p)?;
                    Ok(Some(bytes))
                }
                OverVal::Base => read_base_verified(base, rel, o.kind, &o.hash),
            },
        }
    };

    for (member, input) in inputs.iter().enumerate() {
        // Read assertions come first and bind under EVERY policy. They
        // are the member's declared premises. Inside a train they run
        // against the overlay too: if an earlier member breaks a later
        // member's premise, the train must not land.
        for a in &input.cs.asserts {
            touch_base(&a.path, &mut base_expect);
            let eff = effective(&overlay, view, &a.path);
            let ok = match &eff {
                Eff::Absent => a.hash.is_none(),
                Eff::Dir => false,
                Eff::Base(current) => a.hash.as_ref() == Some(&current.hash),
                Eff::Over(current) => a.hash.as_ref() == Some(&current.hash),
            };
            if !ok {
                conflicts.push(a.path.clone());
            }
        }

        for op in flatten(&input.cs.ops) {
            match &op {
                Op::Add {
                    path,
                    kind,
                    hash,
                    mode,
                    ..
                } => {
                    touch_base(path, &mut base_expect);
                    let eff = effective(&overlay, view, path);
                    match eff_identity(&eff) {
                        None if matches!(eff, Eff::Dir) => conflicts.push(path.clone()),
                        None => {
                            put(
                                &mut actions,
                                &mut overlay,
                                path,
                                *kind,
                                *mode,
                                hash,
                                match ours_source(
                                    input.src,
                                    path,
                                    *kind,
                                    hash,
                                    sources.path(),
                                    &mut next_source,
                                )? {
                                    Some(source) => source,
                                    None => return source_moved(input.src, member, path),
                                },
                            );
                            report.applied += 1;
                        }
                        Some((cur, current_kind, current_mode))
                            if cur == *hash && current_kind == *kind && current_mode == *mode =>
                        {
                            report.noop += 1;
                        }
                        Some(_) => match policy {
                            OnConflict::Fail | OnConflict::ThreeWay => conflicts.push(path.clone()),
                            OnConflict::Ours => {
                                put(
                                    &mut actions,
                                    &mut overlay,
                                    path,
                                    *kind,
                                    *mode,
                                    hash,
                                    match ours_source(
                                        input.src,
                                        path,
                                        *kind,
                                        hash,
                                        sources.path(),
                                        &mut next_source,
                                    )? {
                                        Some(source) => source,
                                        None => return source_moved(input.src, member, path),
                                    },
                                );
                                report.forced_ours += 1;
                            }
                            OnConflict::Theirs => report.skipped_theirs += 1,
                        },
                    }
                }
                Op::Modify {
                    path,
                    pre_kind,
                    pre_hash,
                    pre_mode,
                    kind,
                    hash,
                    mode,
                } => {
                    touch_base(path, &mut base_expect);
                    let eff = effective(&overlay, view, path);
                    match eff_identity(&eff) {
                        Some((cur, current_kind, current_mode))
                            if cur == *pre_hash
                                && current_kind == *pre_kind
                                && current_mode == *pre_mode =>
                        {
                            put(
                                &mut actions,
                                &mut overlay,
                                path,
                                *kind,
                                *mode,
                                hash,
                                match ours_source(
                                    input.src,
                                    path,
                                    *kind,
                                    hash,
                                    sources.path(),
                                    &mut next_source,
                                )? {
                                    Some(source) => source,
                                    None => return source_moved(input.src, member, path),
                                },
                            );
                            report.applied += 1;
                        }
                        Some((cur, current_kind, current_mode))
                            if cur == *hash && current_kind == *kind && current_mode == *mode =>
                        {
                            report.noop += 1;
                        }
                        Some((_, current_kind, current_mode)) => match policy {
                            OnConflict::Fail => conflicts.push(path.clone()),
                            OnConflict::Ours => {
                                put(
                                    &mut actions,
                                    &mut overlay,
                                    path,
                                    *kind,
                                    *mode,
                                    hash,
                                    match ours_source(
                                        input.src,
                                        path,
                                        *kind,
                                        hash,
                                        sources.path(),
                                        &mut next_source,
                                    )? {
                                        Some(source) => source,
                                        None => return source_moved(input.src, member, path),
                                    },
                                );
                                report.forced_ours += 1;
                            }
                            OnConflict::Theirs => report.skipped_theirs += 1,
                            OnConflict::ThreeWay => {
                                if *pre_kind != Kind::File
                                    || *kind != Kind::File
                                    || current_kind != Kind::File
                                    || (current_mode != *pre_mode && current_mode != *mode)
                                {
                                    conflicts.push(path.clone());
                                } else {
                                    let Some(anc) = input.src.ancestor_bytes(path, *kind)? else {
                                        return source_moved(input.src, member, path);
                                    };
                                    if hash_bytes(&anc) != *pre_hash {
                                        return source_moved(input.src, member, path);
                                    }
                                    let Some(ours) = input.src.ours_bytes(path, *kind)? else {
                                        return source_moved(input.src, member, path);
                                    };
                                    if hash_bytes(&ours) != *hash {
                                        return source_moved(input.src, member, path);
                                    }
                                    let theirs = match theirs_bytes(&eff, path)? {
                                        Some(b) => b,
                                        None => return Ok(Planned::BaseMoved(path.clone())),
                                    };
                                    match three_way(&anc, &ours, &theirs) {
                                        MergeOutcome::Clean(bytes) => {
                                            let h = hash_bytes(&bytes);
                                            put(
                                                &mut actions,
                                                &mut overlay,
                                                path,
                                                Kind::File,
                                                *mode,
                                                &h,
                                                Source::Bytes(bytes),
                                            );
                                            report.merged += 1;
                                        }
                                        MergeOutcome::Conflict => conflicts.push(path.clone()),
                                    }
                                }
                            }
                        },
                        None => match policy {
                            // modify/delete drift (or a directory in
                            // the way — structural, always conflicts).
                            _ if matches!(eff, Eff::Dir) => conflicts.push(path.clone()),
                            OnConflict::Fail | OnConflict::ThreeWay => conflicts.push(path.clone()),
                            OnConflict::Ours => {
                                put(
                                    &mut actions,
                                    &mut overlay,
                                    path,
                                    *kind,
                                    *mode,
                                    hash,
                                    match ours_source(
                                        input.src,
                                        path,
                                        *kind,
                                        hash,
                                        sources.path(),
                                        &mut next_source,
                                    )? {
                                        Some(source) => source,
                                        None => return source_moved(input.src, member, path),
                                    },
                                );
                                report.forced_ours += 1;
                            }
                            OnConflict::Theirs => report.skipped_theirs += 1,
                        },
                    }
                }
                Op::Remove {
                    path,
                    pre_kind,
                    pre_hash,
                    pre_mode,
                } => {
                    touch_base(path, &mut base_expect);
                    let eff = effective(&overlay, view, path);
                    match eff_identity(&eff) {
                        Some((cur, current_kind, current_mode))
                            if cur == *pre_hash
                                && current_kind == *pre_kind
                                && current_mode == *pre_mode =>
                        {
                            actions.insert(path.clone(), Action::Delete);
                            overlay.insert(path.clone(), None);
                            report.applied += 1;
                        }
                        None if matches!(eff, Eff::Dir) => conflicts.push(path.clone()),
                        None => report.noop += 1,
                        Some(_) => match policy {
                            OnConflict::Fail | OnConflict::ThreeWay => conflicts.push(path.clone()),
                            OnConflict::Ours => {
                                actions.insert(path.clone(), Action::Delete);
                                overlay.insert(path.clone(), None);
                                report.forced_ours += 1;
                            }
                            OnConflict::Theirs => report.skipped_theirs += 1,
                        },
                    }
                }
                Op::Chmod {
                    path,
                    kind,
                    pre_hash,
                    pre_mode,
                    mode,
                } => {
                    touch_base(path, &mut base_expect);
                    let eff = effective(&overlay, view, path);
                    match eff_identity(&eff) {
                        Some((cur, current_kind, current_mode))
                            if cur == *pre_hash
                                && current_kind == *kind
                                && current_mode == *pre_mode =>
                        {
                            set_mode(&mut actions, &mut overlay, view, path, *mode, current_mode);
                            report.applied += 1;
                        }
                        Some((cur, current_kind, current_mode))
                            if cur == *pre_hash
                                && current_kind == *kind
                                && current_mode == *mode =>
                        {
                            report.noop += 1;
                        }
                        Some((_, Kind::File, current_mode)) => match policy {
                            OnConflict::Fail | OnConflict::ThreeWay => conflicts.push(path.clone()),
                            OnConflict::Ours => {
                                set_mode(
                                    &mut actions,
                                    &mut overlay,
                                    view,
                                    path,
                                    *mode,
                                    current_mode,
                                );
                                report.forced_ours += 1;
                            }
                            OnConflict::Theirs => report.skipped_theirs += 1,
                        },
                        Some(_) | None => match policy {
                            OnConflict::Theirs => report.skipped_theirs += 1,
                            OnConflict::Fail | OnConflict::ThreeWay | OnConflict::Ours => {
                                conflicts.push(path.clone());
                            }
                        },
                    }
                }
                Op::Rename { .. } => unreachable!("flattened above"),
            }
        }
    }

    if !conflicts.is_empty() {
        conflicts.sort();
        conflicts.dedup();
        return Err(Error::Conflicts(conflicts));
    }
    let write_set = base_expect.keys().cloned().collect();
    Ok(Planned::Ready(Prepared {
        actions,
        report,
        base_expect,
        write_set,
        _sources: sources,
    }))
}

fn source_moved(src: &dyn Sources, member: usize, path: &str) -> Result<Planned> {
    match src.source_change(path) {
        SourceChange::Retry => Ok(Planned::SourceMoved {
            member,
            path: path.to_string(),
        }),
        SourceChange::Reject(error) => Err(error),
    }
}

fn ours_source(
    src: &dyn Sources,
    rel: &str,
    kind: Kind,
    hash: &str,
    frozen_root: &Path,
    next_source: &mut usize,
) -> Result<Option<Source>> {
    if kind == Kind::File {
        if let Some(p) = src.ours_file(rel) {
            let frozen = frozen_root.join(next_source.to_string());
            *next_source += 1;
            if let Err(error) = reflink_copy::reflink_or_copy(&p, &frozen) {
                let moved = match fs::symlink_metadata(&p) {
                    Ok(metadata) => !metadata.file_type().is_file(),
                    Err(source_error) => source_error.kind() == std::io::ErrorKind::NotFound,
                };
                if moved {
                    return Ok(None);
                }
                return Err(Error::io(&p, error));
            }
            if hash_file(&frozen)? != hash {
                return Ok(None);
            }
            return Ok(Some(Source::FrozenFile(frozen)));
        }
    }
    let Some(bytes) = src.ours_bytes(rel, kind)? else {
        return Ok(None);
    };
    if hash_bytes(&bytes) != hash {
        return Ok(None);
    }
    Ok(Some(Source::Bytes(bytes)))
}

fn put(
    actions: &mut BTreeMap<String, Action>,
    overlay: &mut Overlay,
    rel: &str,
    kind: Kind,
    mode: u32,
    hash: &str,
    source: Source,
) {
    let val = match &source {
        Source::Bytes(b) => OverVal::Bytes(b.clone()),
        Source::FrozenFile(p) => OverVal::File(p.clone()),
    };
    overlay.insert(
        rel.to_string(),
        Some(Over {
            kind,
            hash: hash.to_string(),
            mode,
            val,
        }),
    );
    actions.insert(
        rel.to_string(),
        Action::Put {
            kind,
            source,
            mode,
            hash: hash.to_string(),
        },
    );
}

fn set_mode(
    actions: &mut BTreeMap<String, Action>,
    overlay: &mut Overlay,
    view: &BaseView,
    rel: &str,
    mode: u32,
    pre_mode: u32,
) {
    // A chmod after an earlier Put folds into the Put. A standalone
    // chmod keeps the base content visible to later members through
    // the overlay (same hash, base file as the byte source).
    match actions.get_mut(rel) {
        Some(Action::Put { mode: current, .. }) | Some(Action::SetMode { mode: current, .. }) => {
            *current = mode;
            if let Some(Some(current)) = overlay.get_mut(rel) {
                current.mode = mode;
            }
            return;
        }
        Some(Action::Delete) | None => {}
    }
    actions.insert(rel.to_string(), Action::SetMode { mode, pre_mode });
    if let Some(BaseState::Present(p)) = view.get(rel) {
        overlay.insert(
            rel.to_string(),
            Some(Over {
                kind: p.kind,
                hash: p.hash.clone(),
                mode,
                val: OverVal::Base,
            }),
        );
    }
}

// ---------------------------------------------------------------------
// Revalidation: the whole reason the lock window can be short
// ---------------------------------------------------------------------

/// Under the write-set locks, confirm the base still matches what we
/// planned against. The fast path is a stat compare per path. Only a
/// changed stat forces a hash. Returns the paths that moved; empty
/// means the plan is safe to apply.
pub(crate) fn revalidate(base: &Path, expect: &BTreeMap<String, BaseState>) -> Result<Vec<String>> {
    let mut moved = Vec::new();
    for (rel, want) in expect {
        let now = probe_light(base, rel, want)?;
        if !now {
            moved.push(rel.clone());
        }
    }
    Ok(moved)
}

fn probe_light(base: &Path, rel: &str, want: &BaseState) -> Result<bool> {
    let p = join(base, rel)?;
    let md = match fs::symlink_metadata(&p) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(matches!(want, BaseState::Absent));
        }
        Err(e) => return Err(Error::io(&p, e)),
    };
    match want {
        BaseState::Absent => Ok(false),
        BaseState::Dir => Ok(md.file_type().is_dir()),
        BaseState::Present(exp) => {
            let ft = md.file_type();
            if ft.is_dir() {
                return Ok(false);
            }
            let is_link = ft.is_symlink();
            if (exp.kind == Kind::Symlink) != is_link {
                return Ok(false);
            }
            let mode = md.permissions().mode() & 0o7777;
            if mode != exp.mode {
                return Ok(false);
            }
            if md.len() == exp.size && stat_mtime(&md) == exp.mtime {
                return Ok(true); // unchanged stat, hash trusted
            }
            // Stat moved. The content may still be the same (touch
            // without change). One hash decides.
            let hash = if is_link {
                hash_bytes(fs::read_link(&p).ctx(&p)?.to_string_lossy().as_bytes())
            } else {
                hash_file(&p)?
            };
            Ok(hash == exp.hash)
        }
    }
}

// ---------------------------------------------------------------------
// WAL and apply
// ---------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct WalEntry {
    rel: String,
    backup: Option<String>,
    restore_mode: Option<u32>,
    created: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WalPhase {
    Prepared,
    BackedUp,
    Materialized,
    Retained,
    Committed,
}

#[derive(Serialize, Deserialize)]
struct Wal {
    stage_id: String,
    phase: WalPhase,
    displaced: Option<String>,
    entries: Vec<WalEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WalStep {
    PersistIntent,
    BackupVictims,
    SyncBackups,
    PersistBackedUp,
    Materialize,
    SyncBase,
    PersistMaterialized,
    WriteRetentionIndex,
    MoveRetention,
    SyncRetention,
    PersistRetained,
    PersistCommitted,
    Cleanup,
}

trait WalHook {
    fn step(&mut self, step: WalStep) -> Result<()>;
}

struct NoopWalHook;

impl WalHook for NoopWalHook {
    fn step(&mut self, _step: WalStep) -> Result<()> {
        Ok(())
    }
}

static NEXT_DISPLACED_ID: AtomicU64 = AtomicU64::new(0);

fn wal_dir(state: &Path, id: &str) -> PathBuf {
    state.join("wal").join(id)
}

fn fsync_file(path: &Path) -> Result<()> {
    fs::File::open(path).ctx(path)?.sync_all().ctx(path)
}

fn fsync_dir(path: &Path) -> Result<()> {
    fs::File::open(path).ctx(path)?.sync_all().ctx(path)
}

fn write_json_atomic_synced(path: &Path, value: &impl Serialize) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Err(Error::InvalidPath(path.display().to_string()));
    };
    let mut temporary = tempfile::NamedTempFile::new_in(parent).ctx(parent)?;
    serde_json::to_writer_pretty(temporary.as_file_mut(), value)?;
    temporary.as_file_mut().write_all(b"\n").ctx(path)?;
    temporary.as_file().sync_all().ctx(path)?;
    temporary
        .persist(path)
        .map_err(|error| Error::io(path, error.error))?;
    fsync_dir(parent)
}

fn persist_wal(live: &LiveWal, wal: &Wal) -> Result<()> {
    write_json_atomic_synced(&live.dir.join("wal.json"), wal)
}

fn set_wal_phase(live: &LiveWal, wal: &mut Wal, phase: WalPhase) -> Result<()> {
    wal.phase = phase;
    persist_wal(live, wal)
}

fn backup_index(wal: &Wal) -> BTreeMap<String, String> {
    wal.entries
        .iter()
        .filter_map(|entry| {
            entry
                .backup
                .clone()
                .map(|backup| (backup, entry.rel.clone()))
        })
        .collect()
}

fn displaced_path(state: &Path, rel: &str) -> Result<PathBuf> {
    if !rel.starts_with("displaced/") {
        return Err(Error::InvalidPath(rel.to_string()));
    }
    join(state, rel)
}

fn new_displaced_rel(state: &Path, id: &str) -> String {
    loop {
        let sequence = NEXT_DISPLACED_ID.fetch_add(1, Ordering::Relaxed);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let mut hasher = blake3::Hasher::new();
        hasher.update(id.as_bytes());
        hasher.update(&now.to_le_bytes());
        hasher.update(&std::process::id().to_le_bytes());
        hasher.update(&sequence.to_le_bytes());
        let rel = format!("displaced/{id}-{}", &hasher.finalize().to_hex()[..16]);
        if !state.join(&rel).exists() {
            return rel;
        }
    }
}

/// A live WAL holds a flock for as long as its committer runs. The
/// kernel drops the lock if the committer dies. Recovery uses a
/// try-lock as a liveness test: lock granted means the owner is dead
/// and the WAL is safe to roll back; lock refused means the commit is
/// in flight and must be left alone. No PID files, no heartbeats.
///
/// The lock file is a SIBLING of the WAL dir (`wal/<id>.lock`), not a
/// file inside it, and the owner takes it BEFORE the dir exists. The
/// order is the protocol: if a scanner can see the dir, the lock is
/// already held, so a granted try-lock always means a dead owner.
/// The first design put the lock inside the dir and created the dir
/// first; a scanner could win the lock in that gap and sweep a
/// living committer's WAL. The 1,000-agent rerun caught it.
struct LiveWal {
    dir: PathBuf,
    lock_path: PathBuf,
    _lock: fs::File,
}

fn live_lock_path(state: &Path, id: &str) -> PathBuf {
    state.join("wal").join(format!("{id}.lock"))
}

fn open_live(state: &Path, id: &str) -> Result<LiveWal> {
    let dir = wal_dir(state, id);
    let lp = live_lock_path(state, id);
    if let Some(parent) = lp.parent() {
        fs::create_dir_all(parent).ctx(parent)?;
    }
    let lock = lock::open_lock(&lp)?;
    lock.lock_exclusive().ctx(&lp)?;
    // Only now, with liveness already provable, does the WAL become
    // visible to scanners.
    fs::create_dir_all(dir.join("backup")).ctx(&dir)?;
    Ok(LiveWal {
        dir,
        lock_path: lp,
        _lock: lock,
    })
}

fn rollback(base: &Path, state: &Path, id: &str, wal: &Wal) -> Result<()> {
    let wdir = wal_dir(state, id);
    let backup_dir = wdir.join("backup");
    let displaced = match &wal.displaced {
        Some(rel) => Some(displaced_path(state, rel)?),
        None => None,
    };
    let mut parents = BTreeSet::new();
    for entry in &wal.entries {
        let target = join(base, &entry.rel)?;
        if entry.created {
            match fs::remove_file(&target) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(Error::io(&target, error)),
            }
        }
        if let Some(name) = &entry.backup {
            let local = backup_dir.join(name);
            let retained = displaced.as_ref().map(|dir| dir.join(name));
            let backup = if local.symlink_metadata().is_ok() {
                Some(local)
            } else {
                retained.filter(|path| path.symlink_metadata().is_ok())
            };
            if let Some(backup) = backup {
                match fs::remove_file(&target) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(Error::io(&target, error)),
                }
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).ctx(parent)?;
                    parents.insert(parent.to_path_buf());
                }
                fs::rename(&backup, &target).ctx(&target)?;
            }
        }
        if let Some(mode) = entry.restore_mode {
            match fs::symlink_metadata(&target) {
                Ok(_) => {
                    fs::set_permissions(&target, fs::Permissions::from_mode(mode)).ctx(&target)?;
                    fsync_file(&target)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(Error::io(&target, error)),
            }
        }
        if let Some(parent) = target.parent() {
            parents.insert(parent.to_path_buf());
        }
    }
    for parent in parents {
        fsync_dir(&parent)?;
    }
    if let Some(displaced) = displaced {
        if displaced.exists() {
            fs::remove_dir_all(&displaced).ctx(&displaced)?;
            if let Some(parent) = displaced.parent() {
                fsync_dir(parent)?;
            }
        }
    }
    Ok(())
}

fn rel_hash(rel: &str) -> String {
    blake3::hash(rel.as_bytes()).to_hex()[..12].to_string()
}

fn materialize(base: &Path, rel: &str, action: &Action) -> Result<()> {
    let target = join(base, rel)?;
    let parent = target.parent().unwrap_or(base).to_path_buf();
    fs::create_dir_all(&parent).ctx(&parent)?;
    match action {
        Action::Put {
            kind: Kind::Symlink,
            source,
            ..
        } => {
            let bytes = match source {
                Source::Bytes(b) => b.clone(),
                Source::FrozenFile(p) => fs::read_link(p)
                    .ctx(p)?
                    .to_string_lossy()
                    .into_owned()
                    .into_bytes(),
            };
            let link = String::from_utf8_lossy(&bytes).into_owned();
            std::os::unix::fs::symlink(link, &target).ctx(&target)?;
        }
        Action::Put {
            kind: Kind::File,
            source: Source::Bytes(bytes),
            mode,
            ..
        } => {
            let mut tmp = tempfile::NamedTempFile::new_in(&parent).ctx(&parent)?;
            tmp.write_all(bytes).ctx(&target)?;
            tmp.as_file()
                .set_permissions(fs::Permissions::from_mode(*mode))
                .ctx(&target)?;
            tmp.as_file().sync_all().ctx(&target)?;
            tmp.persist(&target)
                .map_err(|e| Error::io(&target, e.error))?;
        }
        Action::Put {
            kind: Kind::File,
            source: Source::FrozenFile(src),
            mode,
            ..
        } => {
            // The temp name keeps the reserved `.stagefs` prefix, so a
            // concurrent begin's walker never sees it. This closed the
            // begin-vs-commit race the 1,000-agent run surfaced.
            let tmp = parent.join(format!(
                ".stagefs.tmp.{}.{}",
                std::process::id(),
                rel_hash(rel)
            ));
            let _ = fs::remove_file(&tmp);
            reflink_copy::reflink_or_copy(src, &tmp).ctx(&tmp)?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(*mode)).ctx(&tmp)?;
            fsync_file(&tmp)?;
            fs::rename(&tmp, &target).ctx(&target)?;
        }
        Action::Delete => { /* the WAL victim move is the delete */ }
        Action::SetMode { mode, .. } => {
            fs::set_permissions(&target, fs::Permissions::from_mode(*mode)).ctx(&target)?;
            fsync_file(&target)?;
        }
    }
    Ok(())
}

fn sync_backup_renames(base: &Path, live: &LiveWal, wal: &Wal) -> Result<()> {
    fsync_dir(&live.dir.join("backup"))?;
    let mut parents = BTreeSet::new();
    for entry in &wal.entries {
        if entry.backup.is_some() {
            let target = join(base, &entry.rel)?;
            if let Some(parent) = target.parent() {
                parents.insert(parent.to_path_buf());
            }
        }
    }
    for parent in parents {
        fsync_dir(&parent)?;
    }
    Ok(())
}

fn retain_backups(state: &Path, live: &LiveWal, wal: &Wal, hook: &mut impl WalHook) -> Result<()> {
    let Some(rel) = &wal.displaced else {
        return Ok(());
    };
    let backup_dir = live.dir.join("backup");
    hook.step(WalStep::WriteRetentionIndex)?;
    write_json_atomic_synced(&backup_dir.join("index.json"), &backup_index(wal))?;
    let destination = displaced_path(state, rel)?;
    let Some(parent) = destination.parent() else {
        return Err(Error::InvalidPath(destination.display().to_string()));
    };
    fs::create_dir_all(parent).ctx(parent)?;
    fsync_dir(state)?;
    hook.step(WalStep::MoveRetention)?;
    fs::rename(&backup_dir, &destination).ctx(&destination)?;
    hook.step(WalStep::SyncRetention)?;
    fsync_dir(&destination)?;
    fsync_dir(&live.dir)?;
    fsync_dir(parent)?;
    Ok(())
}

fn ensure_committed_retention(state: &Path, id: &str, wal: &Wal) -> Result<()> {
    let Some(rel) = &wal.displaced else {
        return Ok(());
    };
    let destination = displaced_path(state, rel)?;
    let backup_dir = wal_dir(state, id).join("backup");
    if !destination.is_dir() {
        if !backup_dir.is_dir() {
            return Err(Error::io(
                &destination,
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "committed WAL has no retained pre-images",
                ),
            ));
        }
        write_json_atomic_synced(&backup_dir.join("index.json"), &backup_index(wal))?;
        let Some(parent) = destination.parent() else {
            return Err(Error::InvalidPath(destination.display().to_string()));
        };
        fs::create_dir_all(parent).ctx(parent)?;
        fsync_dir(state)?;
        fs::rename(&backup_dir, &destination).ctx(&destination)?;
        fsync_dir(&wal_dir(state, id))?;
    }
    if !destination.join("index.json").is_file() {
        write_json_atomic_synced(&destination.join("index.json"), &backup_index(wal))?;
    }
    fsync_dir(&destination)?;
    if let Some(parent) = destination.parent() {
        fsync_dir(parent)?;
    }
    Ok(())
}

fn cleanup_wal(dir: &Path, lock_path: &Path) {
    let _ = fs::remove_dir_all(dir);
    let _ = fs::remove_file(lock_path);
}

/// Apply a prepared action set under one WAL. Callers hold the
/// write-set locks. The persisted `Committed` phase is the only commit
/// point: earlier failures roll back, while later cleanup is advisory
/// and cannot change a successful result.
pub(crate) fn execute(
    base: &Path,
    state: &Path,
    id: &str,
    actions: &BTreeMap<String, Action>,
) -> Result<Option<String>> {
    execute_inner(base, state, id, actions, &mut NoopWalHook)
}

fn execute_inner(
    base: &Path,
    state: &Path,
    id: &str,
    actions: &BTreeMap<String, Action>,
    hook: &mut impl WalHook,
) -> Result<Option<String>> {
    let live = open_live(state, id)?;
    let mut entries = Vec::with_capacity(actions.len());
    for (i, (rel, a)) in actions.iter().enumerate() {
        let existing = join(base, rel)?.symlink_metadata().is_ok();
        let entry = match a {
            Action::Put { .. } => WalEntry {
                rel: rel.clone(),
                backup: existing.then(|| format!("{i}")),
                restore_mode: None,
                created: !existing,
            },
            Action::Delete => WalEntry {
                rel: rel.clone(),
                backup: existing.then(|| format!("{i}")),
                restore_mode: None,
                created: false,
            },
            Action::SetMode { pre_mode, .. } => WalEntry {
                rel: rel.clone(),
                backup: None,
                restore_mode: Some(*pre_mode),
                created: false,
            },
        };
        entries.push(entry);
    }
    let displaced = entries
        .iter()
        .any(|entry| entry.backup.is_some())
        .then(|| new_displaced_rel(state, id));
    let mut wal = Wal {
        stage_id: id.to_string(),
        phase: WalPhase::Prepared,
        displaced,
        entries,
    };

    let apply = (|| -> Result<()> {
        hook.step(WalStep::PersistIntent)?;
        persist_wal(&live, &wal)?;
        if let Some(parent) = live.dir.parent() {
            fsync_dir(parent)?;
        }

        hook.step(WalStep::BackupVictims)?;
        for entry in &wal.entries {
            if let Some(name) = &entry.backup {
                let from = join(base, &entry.rel)?;
                fs::rename(&from, live.dir.join("backup").join(name)).ctx(&from)?;
            }
        }
        hook.step(WalStep::SyncBackups)?;
        sync_backup_renames(base, &live, &wal)?;
        hook.step(WalStep::PersistBackedUp)?;
        set_wal_phase(&live, &mut wal, WalPhase::BackedUp)?;

        hook.step(WalStep::Materialize)?;
        let mut parents: BTreeSet<PathBuf> = BTreeSet::new();
        for (rel, action) in actions {
            materialize(base, rel, action)?;
            if let Some(p) = join(base, rel)?.parent() {
                parents.insert(p.to_path_buf());
            }
        }
        hook.step(WalStep::SyncBase)?;
        for parent in parents {
            fsync_dir(&parent)?;
        }
        hook.step(WalStep::PersistMaterialized)?;
        set_wal_phase(&live, &mut wal, WalPhase::Materialized)?;

        retain_backups(state, &live, &wal, hook)?;
        hook.step(WalStep::PersistRetained)?;
        set_wal_phase(&live, &mut wal, WalPhase::Retained)?;

        hook.step(WalStep::PersistCommitted)?;
        set_wal_phase(&live, &mut wal, WalPhase::Committed)?;
        Ok(())
    })();

    match apply {
        Ok(()) => {
            let displaced = wal.displaced.clone();
            let cleanup = hook.step(WalStep::Cleanup).is_ok();
            let dir = live.dir.clone();
            let lock_path = live.lock_path.clone();
            drop(live);
            if cleanup {
                cleanup_wal(&dir, &lock_path);
            }
            Ok(displaced)
        }
        Err(error) => {
            let rollback = rollback(base, state, id, &wal);
            let dir = live.dir.clone();
            let lock_path = live.lock_path.clone();
            drop(live);
            match rollback {
                Ok(()) => {
                    cleanup_wal(&dir, &lock_path);
                    Err(error)
                }
                Err(rollback_error) => Err(rollback_error),
            }
        }
    }
}

/// Roll back or finish every WAL whose owner is dead. Called before
/// each commit attempt. A WAL with a held live.lock belongs to a
/// running committer and is skipped.
///
/// `already_exclusive` is set by the one caller that holds the
/// whole-tree lock. Recovery must not take shard locks then: the
/// shard path starts with a SHARED grab of the same global file the
/// caller holds EXCLUSIVE, which would deadlock against ourselves.
pub(crate) fn recover_dead(state: &Path, base: &Path, already_exclusive: bool) -> Result<usize> {
    let wroot = state.join("wal");
    let mut recovered = 0;
    let Ok(rd) = fs::read_dir(wroot) else {
        return Ok(0);
    };
    for entry in rd.flatten() {
        let wdir = entry.path();
        if !wdir.is_dir() {
            continue; // sibling .lock files and stray files
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        let lp = live_lock_path(state, &id);
        // A finishing committer removes its WAL dir while we scan.
        // Every step here tolerates the dir vanishing under us — the
        // same lesson the tree walkers learned at 1,000 agents. A
        // vanished WAL needs no recovery by definition.
        let probe = match lock::open_lock(&lp) {
            Ok(f) => f,
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            Err(e) => return Err(e),
        };
        if probe.try_lock_exclusive().is_err() {
            continue; // owner alive; not ours to touch
        }
        let wal_path = wdir.join("wal.json");
        let wal_bytes = match fs::read(&wal_path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Either the owner died between taking the lock and
                // writing intent (nothing moved; the dir is litter) or
                // it finished and the dir is mid-removal. Both are
                // safe to sweep, lock file included.
                let _ = fs::remove_dir_all(&wdir);
                let _ = fs::remove_file(&lp);
                continue;
            }
            Err(e) => return Err(Error::io(&wal_path, e)),
        };
        let wal: Wal = serde_json::from_slice(&wal_bytes)?;
        // Take the dead WAL's own write-set locks: a live committer on
        // disjoint paths keeps running while we clean up.
        let rels: BTreeSet<String> = wal.entries.iter().map(|e| e.rel.clone()).collect();
        let shards = if already_exclusive {
            None
        } else {
            Some(lock::acquire(state, lock::Scope::WriteSet(&rels))?)
        };
        match wal.phase {
            WalPhase::Committed => ensure_committed_retention(state, &id, &wal)?,
            WalPhase::Prepared
            | WalPhase::BackedUp
            | WalPhase::Materialized
            | WalPhase::Retained => rollback(base, state, &id, &wal)?,
        }
        cleanup_wal(&wdir, &lp);
        drop(shards);
        drop(probe);
        recovered += 1;
    }
    Ok(recovered)
}

fn wal_directory_remains(state: &Path) -> Result<bool> {
    let root = state.join("wal");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(Error::io(&root, error)),
    };
    for entry in entries {
        let entry = entry.ctx(&root)?;
        let path = entry.path();
        if entry.file_type().ctx(&path)?.is_dir() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn prune_displaced(state: &Path) -> Result<usize> {
    let root = state.join("displaced");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(Error::io(&root, error)),
    };
    let mut count = 0;
    for entry in entries {
        entry.ctx(&root)?;
        count += 1;
    }
    fs::remove_dir_all(&root).ctx(&root)?;
    fsync_dir(state)?;
    Ok(count)
}

fn gc_inner(base: impl AsRef<Path>, after_lock: impl FnOnce()) -> Result<usize> {
    let base = fs::canonicalize(base.as_ref()).ctx(base.as_ref())?;
    let state = base.join(crate::STATE_DIR);
    if !state.exists() {
        return Ok(0);
    }
    let _whole = lock::acquire(&state, lock::Scope::Whole)?;
    after_lock();
    recover_dead(&state, &base, true)?;
    if wal_directory_remains(&state)? {
        return Ok(0);
    }
    prune_displaced(&state)
}

/// Delete retained pre-images without crossing a commit's retention window.
///
/// GC takes the whole-base lock because a displaced directory is part of the
/// transaction until its durable commit phase has been recorded.
pub fn gc(base: impl AsRef<Path>) -> Result<usize> {
    gc_inner(base, || {})
}

// ---------------------------------------------------------------------
// Preview: same plan, scratch apply, no WAL
// ---------------------------------------------------------------------

/// Apply actions to a disposable clone. No journal and no fsync: a
/// crash leaves scratch garbage, never a torn base. This produces the
/// tree that verifiers judge.
pub(crate) fn apply_unlogged(root: &Path, actions: &BTreeMap<String, Action>) -> Result<()> {
    for (rel, a) in actions {
        let target = join(root, rel)?;
        match a {
            Action::Put { .. } => {
                if target.symlink_metadata().is_ok() {
                    fs::remove_file(&target).ctx(&target)?;
                }
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).ctx(parent)?;
                }
                match a {
                    Action::Put {
                        kind: Kind::Symlink,
                        source,
                        ..
                    } => {
                        let bytes = match source {
                            Source::Bytes(b) => b.clone(),
                            Source::FrozenFile(p) => fs::read_link(p)
                                .ctx(p)?
                                .to_string_lossy()
                                .into_owned()
                                .into_bytes(),
                        };
                        let link = String::from_utf8_lossy(&bytes).into_owned();
                        std::os::unix::fs::symlink(&link, &target).ctx(&target)?;
                    }
                    Action::Put {
                        source: Source::Bytes(b),
                        mode,
                        ..
                    } => {
                        fs::write(&target, b).ctx(&target)?;
                        fs::set_permissions(&target, fs::Permissions::from_mode(*mode))
                            .ctx(&target)?;
                    }
                    Action::Put {
                        source: Source::FrozenFile(src),
                        mode,
                        ..
                    } => {
                        reflink_copy::reflink_or_copy(src, &target).ctx(&target)?;
                        fs::set_permissions(&target, fs::Permissions::from_mode(*mode))
                            .ctx(&target)?;
                    }
                    _ => unreachable!(),
                }
            }
            Action::Delete => {
                if target.symlink_metadata().is_ok() {
                    fs::remove_file(&target).ctx(&target)?;
                }
            }
            Action::SetMode { mode, .. } => {
                fs::set_permissions(&target, fs::Permissions::from_mode(*mode)).ctx(&target)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changeset::FORMAT_VERSION;

    #[derive(Default)]
    struct RecordingHook {
        fail_at: Option<WalStep>,
        seen: Vec<WalStep>,
    }

    struct BlockingHook {
        reached: std::sync::mpsc::SyncSender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    }

    impl WalHook for RecordingHook {
        fn step(&mut self, step: WalStep) -> Result<()> {
            self.seen.push(step);
            if self.fail_at == Some(step) {
                return Err(Error::io(
                    "injected-fault",
                    std::io::Error::other(format!("{step:?}")),
                ));
            }
            Ok(())
        }
    }

    impl WalHook for BlockingHook {
        fn step(&mut self, step: WalStep) -> Result<()> {
            if step == WalStep::SyncRetention {
                self.reached.send(()).unwrap();
                self.resume.recv().unwrap();
            }
            Ok(())
        }
    }

    fn overwrite_action() -> BTreeMap<String, Action> {
        BTreeMap::from([(
            "file".to_string(),
            Action::Put {
                kind: Kind::File,
                source: Source::Bytes(b"new".to_vec()),
                mode: 0o644,
                hash: hash_bytes(b"new"),
            },
        )])
    }

    struct FileSource {
        path: PathBuf,
    }

    impl Sources for FileSource {
        fn ours_bytes(&self, _rel: &str, _kind: Kind) -> Result<Option<Vec<u8>>> {
            panic!("file sources should use the reflink/copy path")
        }

        fn ours_file(&self, _rel: &str) -> Option<PathBuf> {
            Some(self.path.clone())
        }

        fn ancestor_bytes(&self, _rel: &str, _kind: Kind) -> Result<Option<Vec<u8>>> {
            unreachable!()
        }

        fn source_change(&self, _rel: &str) -> SourceChange {
            SourceChange::Retry
        }
    }

    #[test]
    fn prepared_file_source_is_immutable() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base");
        fs::create_dir(&base).unwrap();
        let source = root.path().join("source");
        let original = vec![b'A'; 2 * 1024 * 1024];
        fs::write(&source, &original).unwrap();
        let hash = hash_bytes(&original);
        let changeset = Changeset {
            stagefs: FORMAT_VERSION,
            stage_id: "000000000000".into(),
            ops: vec![Op::Add {
                path: "landed".into(),
                kind: Kind::File,
                hash,
                mode: 0o644,
                size: original.len() as u64,
            }],
            asserts: Vec::new(),
        };
        let source = FileSource {
            path: source.clone(),
        };
        let input = PlanInput {
            cs: &changeset,
            src: &source,
        };
        let mut view = BaseView::new();
        view.insert("landed".into(), BaseState::Absent);
        let prepared =
            match plan_for(&[input], &view, &base, root.path(), OnConflict::Fail).unwrap() {
                Planned::Ready(prepared) => prepared,
                Planned::BaseMoved(path) => panic!("base moved unexpectedly: {path}"),
                Planned::SourceMoved { path, .. } => panic!("source moved unexpectedly: {path}"),
            };

        fs::write(source.path, vec![b'B'; original.len()]).unwrap();
        apply_unlogged(&base, &prepared.actions).unwrap();

        assert_eq!(fs::read(base.join("landed")).unwrap(), original);
    }

    #[test]
    fn add_mode_zero_is_not_coerced() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base");
        fs::create_dir(&base).unwrap();
        let source_path = root.path().join("source");
        fs::write(&source_path, "content").unwrap();
        let changeset = Changeset {
            stagefs: FORMAT_VERSION,
            stage_id: "000000000000".into(),
            ops: vec![Op::Add {
                path: "landed".into(),
                kind: Kind::File,
                hash: hash_bytes(b"content"),
                mode: 0,
                size: 7,
            }],
            asserts: Vec::new(),
        };
        let source = FileSource { path: source_path };
        let input = PlanInput {
            cs: &changeset,
            src: &source,
        };
        let mut view = BaseView::new();
        view.insert("landed".into(), BaseState::Absent);
        let prepared =
            match plan_for(&[input], &view, &base, root.path(), OnConflict::Fail).unwrap() {
                Planned::Ready(prepared) => prepared,
                Planned::BaseMoved(path) => panic!("base moved unexpectedly: {path}"),
                Planned::SourceMoved { path, .. } => panic!("source moved unexpectedly: {path}"),
            };

        apply_unlogged(&base, &prepared.actions).unwrap();

        let mode = fs::metadata(base.join("landed"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0);
    }

    #[test]
    fn revalidation_detects_mode_only_movement() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path();
        let path = base.join("file");
        fs::write(&path, "content").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let paths = BTreeSet::from(["file".to_string()]);
        let view = probe(base, &paths, None).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let moved = revalidate(base, &view).unwrap();

        assert_eq!(moved, vec!["file".to_string()]);
    }

    #[test]
    fn wal_failures_before_commit_point_roll_back() {
        let failures = [
            WalStep::PersistIntent,
            WalStep::BackupVictims,
            WalStep::SyncBackups,
            WalStep::PersistBackedUp,
            WalStep::Materialize,
            WalStep::SyncBase,
            WalStep::PersistMaterialized,
            WalStep::WriteRetentionIndex,
            WalStep::MoveRetention,
            WalStep::SyncRetention,
            WalStep::PersistRetained,
            WalStep::PersistCommitted,
        ];

        for failure in failures {
            let root = tempfile::tempdir().unwrap();
            let base = root.path().join("base");
            let state = base.join(".stagefs");
            fs::create_dir_all(&state).unwrap();
            fs::write(base.join("file"), "old").unwrap();
            let mut hook = RecordingHook {
                fail_at: Some(failure),
                seen: Vec::new(),
            };

            let result = execute_inner(
                &base,
                &state,
                "deadbeef0001",
                &overwrite_action(),
                &mut hook,
            );

            assert!(result.is_err(), "{failure:?} unexpectedly committed");
            assert_eq!(fs::read(base.join("file")).unwrap(), b"old", "{failure:?}");
            recover_dead(&state, &base, false).unwrap();
            assert_eq!(fs::read(base.join("file")).unwrap(), b"old", "{failure:?}");
        }
    }

    #[test]
    fn wal_failure_after_commit_point_returns_success_and_recovers_forward() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base");
        let state = base.join(".stagefs");
        fs::create_dir_all(&state).unwrap();
        fs::write(base.join("file"), "old").unwrap();
        let mut hook = RecordingHook {
            fail_at: Some(WalStep::Cleanup),
            seen: Vec::new(),
        };

        let displaced = execute_inner(
            &base,
            &state,
            "deadbeef0002",
            &overwrite_action(),
            &mut hook,
        )
        .unwrap()
        .unwrap();

        assert_eq!(fs::read(base.join("file")).unwrap(), b"new");
        assert!(state.join(&displaced).is_dir());
        assert_eq!(recover_dead(&state, &base, false).unwrap(), 1);
        assert_eq!(recover_dead(&state, &base, false).unwrap(), 0);
        assert_eq!(fs::read(base.join("file")).unwrap(), b"new");
        assert!(state.join(displaced).join("index.json").is_file());
    }

    #[test]
    fn wal_orders_durability_steps_before_commit_point() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base");
        let state = base.join(".stagefs");
        fs::create_dir_all(&state).unwrap();
        fs::write(base.join("file"), "old").unwrap();
        let mut hook = RecordingHook::default();

        execute_inner(
            &base,
            &state,
            "deadbeef0003",
            &overwrite_action(),
            &mut hook,
        )
        .unwrap();

        assert_eq!(
            hook.seen,
            vec![
                WalStep::PersistIntent,
                WalStep::BackupVictims,
                WalStep::SyncBackups,
                WalStep::PersistBackedUp,
                WalStep::Materialize,
                WalStep::SyncBase,
                WalStep::PersistMaterialized,
                WalStep::WriteRetentionIndex,
                WalStep::MoveRetention,
                WalStep::SyncRetention,
                WalStep::PersistRetained,
                WalStep::PersistCommitted,
                WalStep::Cleanup,
            ]
        );
    }

    #[test]
    fn recovery_is_idempotent_from_every_persisted_phase() {
        for phase in [
            WalPhase::Prepared,
            WalPhase::BackedUp,
            WalPhase::Materialized,
            WalPhase::Retained,
            WalPhase::Committed,
        ] {
            let root = tempfile::tempdir().unwrap();
            let base = root.path().join("base");
            let state = base.join(".stagefs");
            let id = "deadbeef0004";
            let wdir = wal_dir(&state, id);
            fs::create_dir_all(wdir.join("backup")).unwrap();
            let displaced = format!("displaced/{id}-recovery");
            let wal = Wal {
                stage_id: id.to_string(),
                phase,
                displaced: Some(displaced.clone()),
                entries: vec![WalEntry {
                    rel: "file".to_string(),
                    backup: Some("0".to_string()),
                    restore_mode: None,
                    created: false,
                }],
            };
            match phase {
                WalPhase::Prepared => fs::write(base.join("file"), "old").unwrap(),
                WalPhase::BackedUp => fs::write(wdir.join("backup/0"), "old").unwrap(),
                WalPhase::Materialized => {
                    fs::write(wdir.join("backup/0"), "old").unwrap();
                    fs::write(base.join("file"), "new").unwrap();
                }
                WalPhase::Retained | WalPhase::Committed => {
                    fs::write(base.join("file"), "new").unwrap();
                    let destination = state.join(&displaced);
                    fs::create_dir_all(&destination).unwrap();
                    fs::write(destination.join("0"), "old").unwrap();
                    fs::write(
                        destination.join("index.json"),
                        serde_json::to_vec(&backup_index(&wal)).unwrap(),
                    )
                    .unwrap();
                    fs::remove_dir(wdir.join("backup")).unwrap();
                }
            }
            fs::write(wdir.join("wal.json"), serde_json::to_vec(&wal).unwrap()).unwrap();

            assert_eq!(recover_dead(&state, &base, false).unwrap(), 1);
            assert_eq!(recover_dead(&state, &base, false).unwrap(), 0);
            let expected = match phase {
                WalPhase::Committed => b"new".as_slice(),
                WalPhase::Prepared
                | WalPhase::BackedUp
                | WalPhase::Materialized
                | WalPhase::Retained => b"old".as_slice(),
            };
            assert_eq!(fs::read(base.join("file")).unwrap(), expected, "{phase:?}");
            assert_eq!(state.join(displaced).exists(), phase == WalPhase::Committed);
        }
    }

    #[test]
    fn gc_waits_until_commit_retention_is_finished() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base");
        let state = base.join(".stagefs");
        fs::create_dir_all(&state).unwrap();
        fs::write(base.join("file"), "old").unwrap();
        let actions = overwrite_action();
        let paths = BTreeSet::from(["file".to_string()]);
        let (reached_tx, reached_rx) = std::sync::mpsc::sync_channel(0);
        let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel(0);
        let (gc_started_tx, gc_started_rx) = std::sync::mpsc::sync_channel(0);
        let (gc_locked_tx, gc_locked_rx) = std::sync::mpsc::sync_channel(0);

        std::thread::scope(|scope| {
            let commit = scope.spawn(|| {
                let _locks = lock::acquire(&state, lock::Scope::WriteSet(&paths)).unwrap();
                let mut hook = BlockingHook {
                    reached: reached_tx,
                    resume: resume_rx,
                };
                execute_inner(&base, &state, "deadbeef0005", &actions, &mut hook)
            });
            reached_rx.recv().unwrap();
            let retained = fs::read_dir(state.join("displaced"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            assert!(retained.is_dir());

            let gc = scope.spawn(|| {
                gc_started_tx.send(()).unwrap();
                gc_inner(&base, || gc_locked_tx.send(()).unwrap())
            });
            gc_started_rx.recv().unwrap();
            assert!(
                gc_locked_rx
                    .recv_timeout(std::time::Duration::from_millis(100))
                    .is_err(),
                "GC acquired the whole-base lock during commit finalization"
            );
            assert!(retained.is_dir());

            resume_tx.send(()).unwrap();
            assert!(commit.join().unwrap().unwrap().is_some());
            gc_locked_rx.recv().unwrap();
            assert_eq!(gc.join().unwrap().unwrap(), 1);
        });

        assert_eq!(fs::read_to_string(base.join("file")).unwrap(), "new");
        assert!(!state.join("displaced").exists());
    }

    #[test]
    fn gc_recovers_an_incomplete_retention_before_pruning() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base");
        let state = base.join(".stagefs");
        let id = "deadbeef0006";
        let wdir = wal_dir(&state, id);
        let displaced = format!("displaced/{id}-recovery");
        let destination = state.join(&displaced);
        fs::create_dir_all(&destination).unwrap();
        fs::create_dir_all(&wdir).unwrap();
        fs::write(base.join("file"), "new").unwrap();
        fs::write(destination.join("0"), "old").unwrap();
        let wal = Wal {
            stage_id: id.to_string(),
            phase: WalPhase::Retained,
            displaced: Some(displaced.clone()),
            entries: vec![WalEntry {
                rel: "file".to_string(),
                backup: Some("0".to_string()),
                restore_mode: None,
                created: false,
            }],
        };
        fs::write(
            destination.join("index.json"),
            serde_json::to_vec(&backup_index(&wal)).unwrap(),
        )
        .unwrap();
        fs::write(wdir.join("wal.json"), serde_json::to_vec(&wal).unwrap()).unwrap();

        let pruned = gc_inner(&base, || {}).unwrap();

        assert_eq!(pruned, 0);
        assert_eq!(fs::read_to_string(base.join("file")).unwrap(), "old");
        assert!(!destination.exists());
        assert_eq!(recover_dead(&state, &base, false).unwrap(), 0);
    }

    #[test]
    fn gc_leaves_displaced_content_while_wal_recovery_is_active() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base");
        let state = base.join(".stagefs");
        let retained = state.join("displaced/older");
        fs::create_dir_all(&retained).unwrap();
        fs::write(retained.join("0"), "old").unwrap();
        let live = open_live(&state, "deadbeef0007").unwrap();

        let pruned = gc_inner(&base, || {}).unwrap();

        assert_eq!(pruned, 0);
        assert!(retained.is_dir());
        drop(live);
    }

    struct MergeSource {
        ancestor: Vec<u8>,
        ours: Vec<u8>,
    }

    impl Sources for MergeSource {
        fn ours_bytes(&self, _rel: &str, _kind: Kind) -> Result<Option<Vec<u8>>> {
            Ok(Some(self.ours.clone()))
        }

        fn ours_file(&self, _rel: &str) -> Option<PathBuf> {
            None
        }

        fn ancestor_bytes(&self, _rel: &str, _kind: Kind) -> Result<Option<Vec<u8>>> {
            Ok(Some(self.ancestor.clone()))
        }

        fn source_change(&self, _rel: &str) -> SourceChange {
            SourceChange::Retry
        }
    }

    #[test]
    fn three_way_merge_rejects_changed_post_image_bytes() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base");
        fs::create_dir(&base).unwrap();
        fs::write(base.join("file"), "one\ntwo\nTHREE\n").unwrap();
        let ancestor = b"one\ntwo\nthree\n".to_vec();
        let expected = b"ONE\ntwo\nthree\n".to_vec();
        let changeset = Changeset {
            stagefs: FORMAT_VERSION,
            stage_id: "000000000000".into(),
            ops: vec![Op::Modify {
                path: "file".into(),
                pre_kind: Kind::File,
                pre_hash: hash_bytes(&ancestor),
                pre_mode: 0o644,
                kind: Kind::File,
                hash: hash_bytes(&expected),
                mode: 0o644,
            }],
            asserts: Vec::new(),
        };
        let source = MergeSource {
            ancestor,
            ours: b"MOVED\ntwo\nthree\n".to_vec(),
        };
        let input = PlanInput {
            cs: &changeset,
            src: &source,
        };
        let paths = BTreeSet::from(["file".to_string()]);
        let view = probe(&base, &paths, None).unwrap();

        let planned = plan_for(&[input], &view, &base, root.path(), OnConflict::ThreeWay).unwrap();

        match planned {
            Planned::SourceMoved { path, .. } => assert_eq!(path, "file"),
            Planned::BaseMoved(path) => panic!("base moved unexpectedly: {path}"),
            Planned::Ready(_) => panic!("changed post-image bytes were merged"),
        }
    }
}
