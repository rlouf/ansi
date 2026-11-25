//! The control plane: load members, run the optimistic pipeline.
//!
//! One pipeline serves three callers. A normal commit is a train of
//! one stage. A pack apply is a train of one pack. A train is a train.
//! One code path means one set of invariants to trust.
//!
//! The pipeline is the Kung–Robinson loop:
//!
//! 1. Recover any dead WAL (its owner's locks died with it).
//! 2. Prepare outside all locks: changesets, probe, plan, merge
//!    bytes. This is the expensive part and nobody waits for it.
//! 3. Lock the write-set. Revalidate: did the probed paths move?
//! 4. Unmoved: apply under one WAL and return. Moved: unlock, back
//!    off, plan again with fresh facts.
//!
//! The retry is bounded. A path that keeps moving means a live
//! committer is racing us on the same bytes; after a few rounds we
//! stop and name the paths instead of spinning forever. Note the
//! distinction the loop preserves: a *policy* conflict (drift the
//! policy cannot resolve) fails on the first attempt with no retry —
//! retrying cannot change a verdict. Only *movement between probe and
//! lock* retries, because fresh facts can change the plan.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::commit::{self, OnConflict, PlanInput, Planned, SourceChange, Sources};
use crate::error::{Error, IoCtx, Result};
use crate::lock;
use crate::manifest::Kind;
use crate::pack::PackSrc;
use crate::paths::join;
use crate::stage::Stage;
use crate::{CommitReport, STATE_DIR};

/// How many times the pipeline re-plans after the base moves under
/// it. Six rounds with backoff outlasts any burst of disjoint-ish
/// traffic; a path still moving after six rounds is a genuine hot
/// spot that policy, not spinning, should handle.
const MAX_TRIES: u32 = 6;

/// One participant in a train.
pub enum MemberSpec {
    /// A stage on this base, by id.
    Stage(String),
    /// A pack directory produced by `stage export`.
    Pack(PathBuf),
}

/// What a landed train reports.
#[derive(Debug)]
pub struct Landed {
    pub members: usize,
    pub report: CommitReport,
}

/// Content sources for a stage: ours from work/, ancestors from
/// orig/. `ours_file` lets the planner reflink into private storage
/// before it trusts or applies the bytes.
pub(crate) struct StageSrc {
    work: PathBuf,
    orig: PathBuf,
}

impl StageSrc {
    pub(crate) fn new(work: PathBuf, orig: PathBuf) -> Self {
        Self { work, orig }
    }
}

impl Sources for StageSrc {
    fn ours_bytes(&self, rel: &str, kind: Kind) -> Result<Option<Vec<u8>>> {
        read_kind(&self.work, rel, kind)
    }
    fn ours_file(&self, rel: &str) -> Option<PathBuf> {
        Some(self.work.join(rel))
    }
    fn ancestor_bytes(&self, rel: &str, kind: Kind) -> Result<Option<Vec<u8>>> {
        read_kind(&self.orig, rel, kind)
    }
    fn source_change(&self, _rel: &str) -> SourceChange {
        SourceChange::Retry
    }
}

fn read_kind(root: &Path, rel: &str, kind: Kind) -> Result<Option<Vec<u8>>> {
    let p = join(root, rel)?;
    let metadata = match fs::symlink_metadata(&p) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io(&p, error)),
    };
    let has_expected_kind = match kind {
        Kind::File => metadata.file_type().is_file(),
        Kind::Symlink => metadata.file_type().is_symlink(),
    };
    if !has_expected_kind {
        return Ok(None);
    }
    let bytes = match kind {
        Kind::File => fs::read(&p),
        Kind::Symlink => {
            fs::read_link(&p).map(|target| target.to_string_lossy().into_owned().into_bytes())
        }
    };
    match bytes {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) => {
            let still_has_expected_kind = fs::symlink_metadata(&p)
                .map(|metadata| match kind {
                    Kind::File => metadata.file_type().is_file(),
                    Kind::Symlink => metadata.file_type().is_symlink(),
                })
                .unwrap_or(false);
            if still_has_expected_kind {
                Err(Error::io(&p, error))
            } else {
                Ok(None)
            }
        }
    }
}

enum Loaded {
    Stage(Stage, StageSrc),
    Pack(crate::changeset::Changeset, PackSrc),
}

fn load(base: &Path, specs: &[MemberSpec]) -> Result<Vec<Loaded>> {
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        match spec {
            MemberSpec::Stage(id) => {
                let stage = Stage::open(base, id)?;
                let src = StageSrc::new(stage.path(), stage.orig());
                out.push(Loaded::Stage(stage, src));
            }
            MemberSpec::Pack(dir) => {
                // Packs cross a trust boundary. Load verifies every
                // blob against its own hash and every path against
                // the traversal rules, once, before any planning.
                let (cs, src) = PackSrc::load(dir)?;
                out.push(Loaded::Pack(cs, src));
            }
        }
    }
    Ok(out)
}

fn state_of(base: &Path) -> PathBuf {
    base.join(STATE_DIR)
}

/// Land a set of members on `base` as one durable transaction.
pub fn train(base: impl AsRef<Path>, specs: &[MemberSpec], policy: OnConflict) -> Result<Landed> {
    let base = fs::canonicalize(base.as_ref()).ctx(base.as_ref())?;
    let state = state_of(&base);
    fs::create_dir_all(&state).ctx(&state)?;
    let loaded = load(&base, specs)?;

    // A train gets its own WAL identity. A single stage keeps its
    // stage id, so its displaced content stays traceable to it.
    let train_id = match (specs.len(), specs.first()) {
        (1, Some(MemberSpec::Stage(id))) => id.clone(),
        _ => {
            let mut h = blake3::Hasher::new();
            for s in specs {
                match s {
                    MemberSpec::Stage(id) => h.update(id.as_bytes()),
                    MemberSpec::Pack(p) => h.update(p.to_string_lossy().as_bytes()),
                };
            }
            h.update(&std::process::id().to_le_bytes());
            format!("t-{}", &h.finalize().to_hex()[..12])
        }
    };

    let mut last_moved: Vec<String> = Vec::new();
    let mut exact_stages = BTreeSet::new();
    let mut source_contended = false;
    for attempt in 0..MAX_TRIES {
        commit::recover_dead(&state, &base, false)?;

        // Fresh changesets each attempt: a stage's own statcache makes
        // this O(touched), and fresh facts are the point of a retry.
        let mut css = Vec::with_capacity(loaded.len());
        for (member, m) in loaded.iter().enumerate() {
            match m {
                Loaded::Stage(stage, _) if exact_stages.contains(&member) => {
                    css.push(stage.changeset_exact()?);
                }
                Loaded::Stage(stage, _) => css.push(stage.changeset()?),
                Loaded::Pack(cs, _) => css.push(cs.clone()),
            }
        }
        crate::changeset::validate_composition(&css)?;
        let inputs: Vec<PlanInput<'_>> = css
            .iter()
            .zip(&loaded)
            .map(|(cs, m)| PlanInput {
                cs,
                src: match m {
                    Loaded::Stage(_, s) => s as &dyn Sources,
                    Loaded::Pack(_, s) => s as &dyn Sources,
                },
            })
            .collect();

        let write_set = commit::write_set_of(&inputs);
        if write_set.is_empty() {
            return Ok(Landed {
                members: specs.len(),
                report: CommitReport::default(),
            });
        }

        // Advisory read of the shared cache (JSON + folded log);
        // correctness never depends on it, only speed.
        let shared = commit::load_cache(&state);
        let view = commit::probe(&base, &write_set, Some(&shared))?;

        let prepared = match commit::plan_for(&inputs, &view, &base, &state, policy)? {
            Planned::Ready(p) => p,
            Planned::BaseMoved(path) => {
                // The base changed between probe and read. Not a
                // verdict; just stale facts. Go around.
                last_moved = vec![path];
                source_contended = false;
                backoff(attempt);
                continue;
            }
            Planned::SourceMoved { member, path } => {
                exact_stages.insert(member);
                last_moved = vec![path];
                source_contended = true;
                backoff(attempt);
                continue;
            }
        };
        if prepared.actions.is_empty() {
            return Ok(Landed {
                members: specs.len(),
                report: prepared.report,
            });
        }

        // ---- the short window ----
        let shards = lock::acquire(&state, lock::Scope::WriteSet(&prepared.write_set))?;
        let moved = commit::revalidate(&base, &prepared.base_expect)?;
        if moved.is_empty() {
            let mut report = prepared.report;
            report.displaced = commit::execute(&base, &state, &train_id, &prepared.actions)?;
            let _ = append_cache_log(&state, &base, &prepared.actions);
            drop(shards);
            return Ok(Landed {
                members: specs.len(),
                report,
            });
        }
        drop(shards);
        // ---- window closed; nothing was touched ----

        last_moved = moved;
        source_contended = false;
        backoff(attempt);
    }
    if source_contended {
        Err(Error::SourceContended {
            paths: last_moved,
            tries: MAX_TRIES,
        })
    } else {
        Err(Error::Contended {
            paths: last_moved,
            tries: MAX_TRIES,
        })
    }
}

fn backoff(attempt: u32) {
    // Small and bounded. The goal is to let the racing committer's
    // short window close, not to sleep.
    let ms = 1u64 << attempt.min(5);
    std::thread::sleep(std::time::Duration::from_millis(ms));
}

/// Record this commit's outcomes in the cache's append-only sidecar.
/// One write, O(touched), no lock: measured, a per-commit
/// read-modify-write of the JSON taxed every serial commit
/// O(cache-size), and a blocking lock convoyed threads. Appends of
/// one buffer are offset-atomic under O_APPEND; a torn tail line is
/// skipped by readers (the cache is advisory).
pub(crate) fn append_cache_log(
    state: &Path,
    base: &Path,
    actions: &std::collections::BTreeMap<String, commit::Action>,
) -> Result<()> {
    use std::io::Write as _;
    let mut buf = String::new();
    for (rel, a) in actions {
        match a {
            commit::Action::Delete => {
                buf.push_str("-\t");
                buf.push_str(rel);
                buf.push('\n');
            }
            commit::Action::Put {
                kind: Kind::File,
                hash,
                ..
            } => {
                let p = join(base, rel)?;
                if let Ok(md) = fs::symlink_metadata(&p) {
                    let mt = md
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| (d.as_secs(), d.subsec_nanos()))
                        .unwrap_or((0, 0));
                    buf.push_str(&format!(
                        "{rel}\t{}\t{}\t{}\t{hash}\n",
                        md.len(),
                        mt.0,
                        mt.1
                    ));
                }
            }
            // Symlinks are not cached; a chmod does not change content
            // or mtime, so the existing pairing stays valid.
            _ => {}
        }
    }
    if buf.is_empty() {
        return Ok(());
    }
    let lp = state.join("statcache.log");
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&lp)
        .ctx(&lp)?;
    f.write_all(buf.as_bytes()).ctx(&lp)?;
    Ok(())
}

/// A single-stage commit is a train of one.
pub(crate) fn run_stage(stage: &Stage, policy: OnConflict) -> Result<CommitReport> {
    let landed = train(
        stage.base(),
        &[MemberSpec::Stage(stage.id().to_string())],
        policy,
    )?;
    Ok(landed.report)
}
