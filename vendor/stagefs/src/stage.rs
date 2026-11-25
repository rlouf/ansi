//! Stage lifecycle and on-disk layout.
//!
//! ```text
//! base/.stagefs/
//!   base_statcache.json      # compacted advisory base hash cache
//!   statcache.log            # append-only advisory cache updates
//!   locks/{global,bNNN,cache}
//!   stages/<id>/
//!     meta.json
//!     base_manifest.json     # hashes of orig/ (the ancestor)
//!     statcache.json         # (size, mtime) -> hash memo for work/
//!     asserts.json
//!     asserts.lock
//!     orig/                  # pristine reflink clone: merge ancestor
//!     work/                  # the tree handed to the caller
//!     merged/                # optional conditional future
//!     preview.json           # optional preview fingerprint
//!   wal/<id>.lock            # sibling liveness lock
//!   wal/<id>/{wal.json,backup/}
//!   displaced/<id>-<unique>/ # retained overwritten pre-images
//! ```
//!
//! `orig/` is the design's quiet trick: a second O(metadata) clone taken at
//! `begin` gives commit a true ancestor for diff3 even after the base
//! drifts, and makes changeset computation independent of the live base.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fs4::FileExt;
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};

use crate::changeset::{self, Changeset, Op};
use crate::clone::clone_tree;
use crate::commit::{self, CommitReport, OnConflict, Planned};
use crate::error::{Error, IoCtx, Result};
use crate::lock;
use crate::manifest::{self, Kind, Manifest, StatCache};
use crate::merge::is_binary;
use crate::paths::join;
use crate::STATE_DIR;

#[derive(Clone, Debug, Default)]
pub struct BeginOptions {
    /// Glob patterns (relative, unix-style) excluded from begin capture and
    /// changesets. Exact previews still include their preserved live-base
    /// state. `.stagefs` is always excluded.
    pub ignore: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StageMeta {
    pub id: String,
    pub created_at: (u64, u32),
    pub ignore: Vec<String>,
    /// Files that fell back to byte copy during clone (0 on CoW filesystems).
    pub clone_copied: u64,
}

pub struct Stage {
    base: PathBuf,
    dir: PathBuf,
    meta: StageMeta,
    ignore: GlobSet,
}

static NEXT_STAGE_ID: AtomicU64 = AtomicU64::new(0);

type AssertionMap = BTreeMap<String, Option<String>>;

fn now() -> (u64, u32) {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs(), d.subsec_nanos()),
        Err(_) => (0, 0),
    }
}

fn build_ignore(patterns: &[String]) -> Result<GlobSet> {
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        let trimmed = p.trim_end_matches('/');
        for pat in [trimmed.to_string(), format!("{trimmed}/**")] {
            let glob = Glob::new(&pat).map_err(|_| Error::InvalidPath(p.clone()))?;
            b.add(glob);
        }
    }
    b.build()
        .map_err(|_| Error::InvalidPath(patterns.join(",")))
}

fn state_dir(base: &Path) -> PathBuf {
    base.join(STATE_DIR)
}

fn validate_stage_id(id: &str) -> Result<()> {
    if id.len() != 12 {
        return Err(Error::InvalidStageId(id.to_string()));
    }
    for byte in id.bytes() {
        if !byte.is_ascii_digit() && !(b'a'..=b'f').contains(&byte) {
            return Err(Error::InvalidStageId(id.to_string()));
        }
    }
    Ok(())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    Ok(serde_json::from_slice(&fs::read(path).ctx(path)?)?)
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    fs::write(path, bytes).ctx(path)
}

fn write_json_atomic(path: &Path, value: &impl Serialize) -> Result<()> {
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
    fs::File::open(parent).ctx(parent)?.sync_all().ctx(parent)
}

fn render_mode_change(out: &mut String, before: Option<u32>, after: Option<u32>) {
    match (before, after) {
        (Some(before), Some(after)) if before != after => {
            out.push_str(&format!("old mode {before:04o}\nnew mode {after:04o}\n"));
        }
        (None, Some(after)) => out.push_str(&format!("new file mode {after:04o}\n")),
        (Some(before), None) => out.push_str(&format!("deleted file mode {before:04o}\n")),
        (Some(_), Some(_)) | (None, None) => {}
    }
}

fn render_file_patch(out: &mut String, old: &str, new: &str, before: &[u8], after: &[u8]) {
    out.push_str(&format!("--- {old}\n+++ {new}\n"));
    if is_binary(before) || is_binary(after) {
        out.push_str(&format!("Binary files {old} and {new} differ\n"));
        return;
    }
    let (before, after) = (
        String::from_utf8_lossy(before),
        String::from_utf8_lossy(after),
    );
    let patch = diffy::create_patch(&before, &after).to_string();
    for line in patch.lines().skip(2) {
        out.push_str(line);
        out.push('\n');
    }
}

fn read_symlink(path: &Path) -> Result<String> {
    Ok(fs::read_link(path)
        .ctx(path)?
        .to_string_lossy()
        .escape_debug()
        .to_string())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PreviewMeta {
    policy: String,
    fingerprint: String,
    report: CommitReport,
}

fn policy_str(p: OnConflict) -> &'static str {
    match p {
        OnConflict::Fail => "fail",
        OnConflict::ThreeWay => "three-way",
        OnConflict::Ours => "ours",
        OnConflict::Theirs => "theirs",
    }
}

fn parse_policy(s: &str) -> Result<OnConflict> {
    Ok(match s {
        "fail" => OnConflict::Fail,
        "three-way" => OnConflict::ThreeWay,
        "ours" => OnConflict::Ours,
        "theirs" => OnConflict::Theirs,
        other => return Err(Error::InvalidPath(other.to_string())),
    })
}

/// Content-derived identity of (world, proposal): base entries minus mtimes
/// (a clone changes mtimes, never content) plus the serialized changeset.
/// Equal fingerprints mean the previewed plan replays byte-identically.
fn fingerprint(base: &Manifest, cs: &Changeset) -> Result<String> {
    let mut h = blake3::Hasher::new();
    for (path, e) in base {
        h.update(path.as_bytes());
        h.update(&[0]);
        h.update(match e.kind {
            Kind::File => b"f",
            Kind::Symlink => b"s",
        });
        h.update(e.hash.as_bytes());
        h.update(&e.mode.to_le_bytes());
    }
    h.update(&serde_json::to_vec(cs)?);
    Ok(h.finalize().to_hex().to_string())
}

impl Stage {
    /// Snapshot `base` and hand back a writable clone. O(metadata) on CoW
    /// filesystems; a plain copy elsewhere (reported in [`StageMeta`]).
    pub fn begin(base: impl AsRef<Path>, opts: BeginOptions) -> Result<Stage> {
        let base = fs::canonicalize(base.as_ref()).ctx(base.as_ref())?;
        let ignore = build_ignore(&opts.ignore)?;
        let state = state_dir(&base);
        fs::create_dir_all(state.join("stages")).ctx(&state)?;
        commit::recover_dead(&state, &base, false)?;

        let (secs, nanos) = now();
        let (id, dir) = loop {
            let sequence = NEXT_STAGE_ID.fetch_add(1, Ordering::Relaxed);
            let mut hasher = blake3::Hasher::new();
            hasher.update(&secs.to_le_bytes());
            hasher.update(&nanos.to_le_bytes());
            hasher.update(&std::process::id().to_le_bytes());
            hasher.update(&sequence.to_le_bytes());
            hasher.update(base.to_string_lossy().as_bytes());
            let id = hasher.finalize().to_hex()[..12].to_string();
            let dir = state.join("stages").join(&id);
            match fs::create_dir(&dir) {
                Ok(()) => break (id, dir),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(Error::io(&dir, error)),
            }
        };
        let orig = dir.join("orig");
        let work = dir.join("work");

        // base -> orig, then orig -> work: the two trees are identical even
        // if the base is being written to while we clone.
        let cloned = clone_tree(&base, &orig, &ignore)?;
        let stats = cloned.stats;
        clone_tree(&orig, &work, &ignore)?;

        let base_manifest = manifest::snapshot(&orig, &ignore, None)?;

        // Seed the SHARED base stat cache: base's stats at copy instant,
        // paired with orig's content hashes (identical bytes by
        // construction). Makes the first commit O(touched), not O(tree).
        {
            // The seed is a read-merge-write on a file other committers
            // also merge into; the cache lock keeps late begins from
            // erasing fresh commit entries. Non-blocking: a fleet of
            // begins must not queue on an advisory cache.
            if let Some(_cache_guard) = lock::try_lock_cache(&state)? {
                // Compaction rides along: fold the sidecar log into the
                // map before merging our seed, then truncate it.
                let mut shared: StatCache = commit::load_cache(&state);
                for (rel, size, mtime) in &cloned.src_stats {
                    if let Some(e) = base_manifest.get(rel) {
                        if e.kind == Kind::File {
                            shared.insert(rel.clone(), (*size, *mtime, e.hash.clone()));
                        }
                    }
                }
                let _ = write_json(&state.join("base_statcache.json"), &shared);
                let _ = fs::write(state.join("statcache.log"), b"");
            }
        }
        // Seed the stat cache from work's fresh stats + orig's known hashes:
        // the first changeset() after an agent run only rehashes what moved.
        let mut cache = StatCache::new();
        for (rel, e) in &base_manifest {
            if e.kind == Kind::File {
                let p = join(&work, rel)?;
                if let Ok(md) = fs::symlink_metadata(&p) {
                    let mt = md
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| (d.as_secs(), d.subsec_nanos()))
                        .unwrap_or((0, 0));
                    cache.insert(rel.clone(), (md.len(), mt, e.hash.clone()));
                }
            }
        }

        let meta = StageMeta {
            id: id.clone(),
            created_at: (secs, nanos),
            ignore: opts.ignore.clone(),
            clone_copied: stats.copied,
        };
        write_json(&dir.join("meta.json"), &meta)?;
        write_json(&dir.join("base_manifest.json"), &base_manifest)?;
        write_json(&dir.join("statcache.json"), &cache)?;
        write_json_atomic(&dir.join("asserts.json"), &AssertionMap::new())?;

        Ok(Stage {
            base,
            dir,
            meta,
            ignore,
        })
    }

    pub fn open(base: impl AsRef<Path>, id: &str) -> Result<Stage> {
        validate_stage_id(id)?;
        let base = fs::canonicalize(base.as_ref()).ctx(base.as_ref())?;
        let dir = state_dir(&base).join("stages").join(id);
        let is_directory = match fs::symlink_metadata(&dir) {
            Ok(metadata) => metadata.file_type().is_dir(),
            Err(_) => false,
        };
        if !is_directory {
            return Err(Error::StageNotFound(id.to_string()));
        }
        let meta: StageMeta = read_json(&dir.join("meta.json"))?;
        if meta.id != id {
            return Err(Error::StageIdMismatch {
                requested: id.to_string(),
                stored: meta.id,
            });
        }
        let ignore = build_ignore(&meta.ignore)?;
        let stage = Stage {
            base,
            dir,
            meta,
            ignore,
        };
        stage.recover()?;
        Ok(stage)
    }

    /// Most recently created stage for this base.
    pub fn latest(base: impl AsRef<Path>) -> Result<Stage> {
        let mut metas = Self::list(&base)?;
        metas.sort_by_key(|m| m.created_at);
        let last = metas.pop().ok_or(Error::NoStages)?;
        Self::open(base, &last.id)
    }

    pub fn list(base: impl AsRef<Path>) -> Result<Vec<StageMeta>> {
        let stages = state_dir(base.as_ref()).join("stages");
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(stages) {
            for entry in rd.flatten() {
                let meta_path = entry.path().join("meta.json");
                if meta_path.is_file() {
                    out.push(read_json::<StageMeta>(&meta_path)?);
                }
            }
        }
        out.sort_by_key(|m| m.created_at);
        Ok(out)
    }

    pub fn id(&self) -> &str {
        &self.meta.id
    }

    /// The (canonicalized) base this stage forks from and commits into.
    pub fn base(&self) -> &Path {
        &self.base
    }

    pub fn meta(&self) -> &StageMeta {
        &self.meta
    }

    /// The writable tree. Point tools, editors, or agents here.
    pub fn path(&self) -> PathBuf {
        self.dir.join("work")
    }

    pub(crate) fn orig(&self) -> PathBuf {
        self.dir.join("orig")
    }

    fn recover(&self) -> Result<()> {
        commit::recover_dead(&state_dir(&self.base), &self.base, false)?;
        Ok(())
    }

    /// Declare a read dependency: the base's `rel` must still contain what
    /// this stage saw at `begin` (or still be absent) for any commit of this
    /// stage to land. Enforced under every conflict policy. This is how an
    /// agent runtime — which, unlike a filesystem diff, knows what it read —
    /// pins the premises of its work and closes the write-skew gap. Limit
    /// `rel` to the captured namespace: an existing ignored path is absent
    /// from the begin manifest, so asserting it records an absence premise
    /// and prevents commit while that path remains.
    pub fn assert_read(&self, rel: &str) -> Result<()> {
        crate::paths::validate_rel(rel)?;
        let base_manifest: Manifest = read_json(&self.dir.join("base_manifest.json"))?;
        let lock_path = self.dir.join("asserts.lock");
        let assertion_lock = lock::open_lock(&lock_path)?;
        FileExt::lock_exclusive(&assertion_lock).ctx(&lock_path)?;
        let assertions_path = self.dir.join("asserts.json");
        let mut map: AssertionMap = read_json(&assertions_path)?;
        map.insert(
            rel.to_string(),
            base_manifest.get(rel).map(|e| e.hash.clone()),
        );
        write_json_atomic(&assertions_path, &map)
    }

    /// Diff `orig` against `work`. Repeated calls only rehash files whose
    /// (size, mtime) changed. Declared read assertions ride along.
    pub fn changeset(&self) -> Result<Changeset> {
        let assertions: AssertionMap = read_json(&self.dir.join("asserts.json"))?;
        let base_manifest: Manifest = read_json(&self.dir.join("base_manifest.json"))?;
        let cache: StatCache = read_json(&self.dir.join("statcache.json"))?;
        let work_manifest = manifest::snapshot(&self.path(), &self.ignore, Some(&cache))?;
        write_json(
            &self.dir.join("statcache.json"),
            &manifest::to_stat_cache(&work_manifest),
        )?;
        self.changeset_from_manifests(assertions, &base_manifest, &work_manifest)
    }

    pub(crate) fn changeset_exact(&self) -> Result<Changeset> {
        let assertions: AssertionMap = read_json(&self.dir.join("asserts.json"))?;
        let base_manifest: Manifest = read_json(&self.dir.join("base_manifest.json"))?;
        let work_manifest = manifest::snapshot(&self.path(), &self.ignore, None)?;
        self.changeset_from_manifests(assertions, &base_manifest, &work_manifest)
    }

    fn changeset_from_manifests(
        &self,
        assertions: AssertionMap,
        base_manifest: &Manifest,
        work_manifest: &Manifest,
    ) -> Result<Changeset> {
        let mut cs = changeset::compute(&self.meta.id, base_manifest, work_manifest);
        for (path, hash) in assertions {
            cs.asserts.push(crate::changeset::Assert { path, hash });
        }
        cs.validate()?;
        Ok(cs)
    }

    /// Apply the changeset to the base as one durable transaction. Drift
    /// beyond the policy's reach aborts before mutation; crashes before the
    /// commit point are rolled back by the next stage operation. Unlocked
    /// readers can observe the multi-file rename sequence while it runs.
    pub fn commit(&self, policy: OnConflict) -> Result<CommitReport> {
        // A commit is a train of one. The pipeline prepares outside
        // the locks, freezes only this changeset's write-set, and
        // retries with fresh facts if the base moved in the gap.
        crate::train::run_stage(self, policy)
    }

    /// Materialize the supported file/symlink state a commit under `policy`
    /// would produce into `<stage>/merged/`, without touching the base.
    /// Returns the report and the merged tree's path — point your validator
    /// (tests, compiler, human) at it, then land it with
    /// [`Stage::commit_previewed`].
    pub fn merge_preview(&self, policy: OnConflict) -> Result<(CommitReport, PathBuf)> {
        let merged = self.dir.join("merged");
        let _ = fs::remove_dir_all(&merged);
        let _ = fs::remove_file(self.dir.join("preview.json"));
        let complete_tree = build_ignore(&[])?;

        // Clone the live base, then treat the clone as "the world": plan
        // reads theirs-bytes from it, apply mutates it. The live base is
        // only ever read. User-ignored paths are included because commit
        // leaves them in place and the preview represents the whole future.
        clone_tree(&self.base, &merged, &complete_tree)?;
        let base_at_preview = manifest::snapshot(&merged, &complete_tree, None)?;
        let cs = self.changeset_exact()?;
        let fp = fingerprint(&base_at_preview, &cs)?;

        let src = crate::train::StageSrc::new(self.path(), self.orig());
        let input = commit::PlanInput { cs: &cs, src: &src };
        let inputs = [input];
        let ws = commit::write_set_of(&inputs);
        let view = commit::view_from_manifest(&base_at_preview, &ws);
        // theirs-bytes for merges come from the clone. The live base
        // is never consulted, so a preview cannot race committers and
        // Moved is unreachable.
        let state = state_dir(&self.base);
        match commit::plan_for(&inputs, &view, &merged, &state, policy) {
            Ok(Planned::Ready(p)) => {
                commit::apply_unlogged(&merged, &p.actions)?;
                write_json(
                    &self.dir.join("preview.json"),
                    &PreviewMeta {
                        policy: policy_str(policy).to_string(),
                        fingerprint: fp,
                        report: p.report.clone(),
                    },
                )?;
                Ok((p.report, merged))
            }
            Ok(Planned::BaseMoved(path)) => Err(Error::InvalidPath(format!(
                "preview clone changed underneath us at {path}; this is a bug"
            ))),
            Ok(Planned::SourceMoved { path, .. }) => Err(Error::SourceContended {
                paths: vec![path],
                tries: 1,
            }),
            Err(e) => {
                let _ = fs::remove_dir_all(&merged);
                Err(e)
            }
        }
    }

    /// Land exactly what [`Stage::merge_preview`] materialized in the
    /// supported file/symlink namespace. If the base identity or exact
    /// changeset changed since the preview, refuse with
    /// [`Error::PreviewStale`] — the reviewed bytes and applied bytes must
    /// match. Ignored work-tree edits are outside the changeset and do not
    /// stale it.
    pub fn commit_previewed(&self) -> Result<CommitReport> {
        let pv: PreviewMeta = read_json(&self.dir.join("preview.json"))
            .map_err(|_| Error::NoPreview(self.meta.id.clone()))?;
        let policy = parse_policy(&pv.policy)?;
        let state = state_dir(&self.base);
        // Recovery first: it takes shared locks of its own, and we are
        // about to hold the world exclusively.
        commit::recover_dead(&state, &self.base, false)?;
        // The previewed promise is about the WHOLE tree: the bytes a
        // verifier judged are the bytes that land, and nothing else
        // moves. So this one path keeps the whole-base lock —
        // exclusive on the global file every sharded committer holds
        // shared. Fleets pause briefly; the verified tree stays exact.
        // (flock has no fairness queue; under a continuous fleet this
        // waiter can starve. Documented, accepted: previews are the
        // human-cadence path.)
        let _whole = lock::acquire(&state, lock::Scope::Whole)?;
        commit::recover_dead(&state, &self.base, true)?;
        let cs = self.changeset_exact()?;
        let complete_tree = build_ignore(&[])?;
        let base_now = manifest::snapshot(&self.base, &complete_tree, None)?;
        // A wholesale cache rewrite (and log truncation) is safe here
        // and only here: nobody else can write while we hold the
        // world.
        let _ = write_json(
            &state.join("base_statcache.json"),
            &manifest::to_stat_cache(&base_now),
        );
        let _ = fs::write(state.join("statcache.log"), b"");
        if fingerprint(&base_now, &cs)? != pv.fingerprint {
            return Err(Error::PreviewStale);
        }
        let src = crate::train::StageSrc::new(self.path(), self.orig());
        let input = commit::PlanInput { cs: &cs, src: &src };
        let inputs = [input];
        let ws = commit::write_set_of(&inputs);
        let view = commit::view_from_manifest(&base_now, &ws);
        match commit::plan_for(&inputs, &view, &self.base, &state, policy)? {
            Planned::BaseMoved(_) => unreachable!("base is frozen under the whole-tree lock"),
            Planned::SourceMoved { .. } => Err(Error::PreviewStale),
            Planned::Ready(p) => {
                if p.actions.is_empty() {
                    return Ok(p.report);
                }
                let mut report = p.report;
                report.displaced = commit::execute(&self.base, &state, &self.meta.id, &p.actions)?;
                let _ = crate::train::append_cache_log(&state, &self.base, &p.actions);
                Ok(report)
            }
        }
    }

    /// Discard the stage and its working tree.
    pub fn abort(self) -> Result<()> {
        let wroot = state_dir(&self.base).join("wal");
        let wal = wroot.join(&self.meta.id);
        // Never delete a WAL whose committer is alive. The held
        // sibling lock is the liveness signal; a granted try-lock
        // means the owner is gone and cleanup is safe.
        let lp = wroot.join(format!("{}.lock", &self.meta.id));
        if let Ok(probe) = lock::open_lock(&lp) {
            if probe.try_lock_exclusive().is_ok() {
                let _ = fs::remove_dir_all(&wal);
                let _ = fs::remove_file(&lp);
            }
        } else {
            let _ = fs::remove_dir_all(&wal);
        }
        fs::remove_dir_all(&self.dir).ctx(&self.dir)
    }

    /// Render every staged content and mode change so the default review
    /// does not hide data that a commit would add, remove, or retarget.
    pub fn render_patches(&self, cs: &Changeset) -> Result<String> {
        let mut out = String::new();
        for op in &cs.ops {
            match op {
                Op::Modify {
                    path,
                    pre_mode,
                    kind: Kind::File,
                    mode,
                    ..
                } => {
                    let before_path = join(&self.orig(), path)?;
                    let after_path = join(&self.path(), path)?;
                    let before = fs::read(&before_path).ctx(&before_path)?;
                    let after = fs::read(&after_path).ctx(&after_path)?;
                    render_mode_change(&mut out, Some(*pre_mode), Some(*mode));
                    render_file_patch(
                        &mut out,
                        &format!("a/{path}"),
                        &format!("b/{path}"),
                        &before,
                        &after,
                    );
                }
                Op::Modify {
                    path,
                    pre_mode,
                    kind: Kind::Symlink,
                    mode,
                    ..
                } => {
                    let before = read_symlink(&join(&self.orig(), path)?)?;
                    let after = read_symlink(&join(&self.path(), path)?)?;
                    render_mode_change(&mut out, Some(*pre_mode), Some(*mode));
                    out.push_str(&format!("symlink: {path} {before} -> {after}\n"));
                }
                Op::Add {
                    path,
                    kind: Kind::File,
                    mode,
                    ..
                } => {
                    let after_path = join(&self.path(), path)?;
                    let after = fs::read(&after_path).ctx(&after_path)?;
                    render_mode_change(&mut out, None, Some(*mode));
                    render_file_patch(&mut out, "/dev/null", &format!("b/{path}"), &[], &after);
                }
                Op::Add {
                    path,
                    kind: Kind::Symlink,
                    mode,
                    ..
                } => {
                    let target = read_symlink(&join(&self.path(), path)?)?;
                    render_mode_change(&mut out, None, Some(*mode));
                    out.push_str(&format!("symlink added: {path} -> {target}\n"));
                }
                Op::Remove {
                    path,
                    pre_kind: Kind::File,
                    pre_mode,
                    ..
                } => {
                    let before_path = join(&self.orig(), path)?;
                    let before = fs::read(&before_path).ctx(&before_path)?;
                    render_mode_change(&mut out, Some(*pre_mode), None);
                    render_file_patch(&mut out, &format!("a/{path}"), "/dev/null", &before, &[]);
                }
                Op::Remove {
                    path,
                    pre_kind: Kind::Symlink,
                    pre_mode,
                    ..
                } => {
                    let target = read_symlink(&join(&self.orig(), path)?)?;
                    render_mode_change(&mut out, Some(*pre_mode), None);
                    out.push_str(&format!("symlink removed: {path} -> {target}\n"));
                }
                Op::Rename {
                    from,
                    to,
                    kind,
                    pre_mode,
                    mode,
                    ..
                } => {
                    render_mode_change(&mut out, Some(*pre_mode), Some(*mode));
                    out.push_str(&format!("renamed: {from} -> {to}\n"));
                    if *kind == Kind::Symlink {
                        let target = read_symlink(&join(&self.path(), to)?)?;
                        out.push_str(&format!("symlink target: {target}\n"));
                    }
                }
                Op::Chmod {
                    path,
                    pre_mode,
                    mode,
                    ..
                } => {
                    render_mode_change(&mut out, Some(*pre_mode), Some(*mode));
                    out.push_str(&format!("mode-only: {path}\n"));
                }
            }
        }
        Ok(out)
    }
}
