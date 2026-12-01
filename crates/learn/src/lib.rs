#![warn(missing_docs)]
//! Self-evolution engine behind `ansi learn`: deterministic read-only
//! friction extraction from the journal, CoW staging via
//! [`ansi_worktree::StagedWorkspace`] + [`ansi_worktree::WriteScope`],
//! static validation, and per-`(workspace, agent)` cursor watermarks.

pub mod error;
pub mod friction;
pub mod stage;
pub mod validate;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use error::LearnError;
pub use friction::{
    EvidenceBundle, FrictionItem, FrictionKind, FrictionReport, LearnFilter, PriorLearnSession,
    SessionDigest, extract_friction, parse_since_duration, write_evidence_bundle,
};
pub use stage::{LearnDiff, LearnStage, LearnTarget, resolve_learn_target};
pub use validate::{ValidationReport, validate_staged_changes};

/// Session name prefix used by `ansi learn` sessions so subsequent runs can
/// exclude them from target friction and surface prior discarded proposals.
pub const LEARN_SESSION_PREFIX: &str = "learn-";

/// Persists the highest journal cursor reviewed by `ansi learn` for each
/// `(workspace, agent)` pair beside the runtime database.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct LearnWatermarkStore {
    #[serde(default)]
    cursors: BTreeMap<String, u64>,
}

impl LearnWatermarkStore {
    /// Returns the watermark file path beside `database`.
    #[must_use]
    pub fn path_for(database: &Path) -> PathBuf {
        let parent = database.parent().unwrap_or_else(|| Path::new("."));
        let stem = database
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("ansi");
        parent.join(format!("{stem}.learn-watermarks.json"))
    }

    /// Loads the watermark store when present, or returns an empty store.
    ///
    /// # Errors
    ///
    /// Returns [`LearnError`] when the file exists but cannot be read or parsed.
    pub fn load(database: &Path) -> Result<Self, LearnError> {
        let path = Self::path_for(database);
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                LearnError::json(format!("cannot parse {}", path.display()), error)
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(LearnError::io(
                format!("cannot read {}", path.display()),
                error,
            )),
        }
    }

    /// Returns the last processed cursor for `(workspace, agent)`.
    #[must_use]
    pub fn get(&self, workspace: Option<&Path>, agent: &str) -> Option<u64> {
        self.cursors.get(&watermark_key(workspace, agent)).copied()
    }

    /// Advances the stored cursor for `(workspace, agent)` monotonically.
    pub fn advance(&mut self, workspace: Option<&Path>, agent: &str, cursor: u64) {
        let key = watermark_key(workspace, agent);
        let current = self.cursors.get(&key).copied().unwrap_or(0);
        if cursor > current {
            self.cursors.insert(key, cursor);
        }
    }

    /// Writes the watermark store atomically beside `database`.
    ///
    /// # Errors
    ///
    /// Returns [`LearnError`] when the file cannot be written.
    pub fn save(&self, database: &Path) -> Result<(), LearnError> {
        let path = Self::path_for(database);
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| {
            LearnError::io(format!("cannot create {}", parent.display()), error)
        })?;
        let mut bytes = serde_json::to_vec_pretty(self)
            .map_err(|error| LearnError::json("cannot encode learn watermarks", error))?;
        bytes.push(b'\n');
        let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|error| {
            LearnError::io(
                format!("cannot create temporary watermark in {}", parent.display()),
                error,
            )
        })?;
        tmp.write_all(&bytes)
            .map_err(|error| LearnError::io(format!("cannot write {}", path.display()), error))?;
        tmp.as_file()
            .sync_all()
            .map_err(|error| LearnError::io(format!("cannot sync {}", path.display()), error))?;
        tmp.persist(&path).map_err(|error| {
            LearnError::io(format!("cannot replace {}", path.display()), error.error)
        })?;
        Ok(())
    }
}

fn watermark_key(workspace: Option<&Path>, agent: &str) -> String {
    let ws = workspace
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "*".to_owned());
    format!("{ws}::{agent}")
}

/// Builds the system instructions for the `ansi learn` session so it favors
/// structural upgrades (`bin/`, `hooks/`, `skills/`, YAML knobs) over prompt bloat.
#[must_use]
pub fn build_learn_instructions(target: &LearnTarget, evidence_fallback_dir: &Path) -> String {
    let slug = &target.slug;
    let scope_note = if target.is_global {
        format!(
            "You are evolving the user-global agent `{slug}` inside a copy-on-write stage of `~/.ansi/`."
        )
    } else {
        format!(
            "You are evolving the workspace agent `{slug}` inside a copy-on-write stage of the repository."
        )
    };
    format!(
        "You are `ansi learn`, an agent-evolution engineer running inside an isolated copy-on-write stage.\n\n\
         {scope_note}\n\n\
         Allowed write scope (enforced strictly before landing):\n\
         - `agents/{slug}/**` (create `agents/{slug}/AGENT.md` if migrating from `agents/{slug}.md` or creating a new agent)\n\
         - `agents/{slug}.md` (only if keeping single-file form; never keep both `agents/{slug}.md` and `agents/{slug}/AGENT.md`)\n\
         - `skills/**`\n\
         Do NOT edit any files outside this scope (never edit `ansi.toml`, source code, or other agents).\n\n\
         Evidence bundle (read-only):\n\
         - Primary path inside VM: `/agent/evidence/friction.json` and `/agent/evidence/sessions/<id>.jsonl`\n\
         - Fallback path (when `/agent/evidence` is not mounted): `{}/friction.json` and `{}/sessions/<id>.jsonl`\n\n\
         Evolution hierarchy — strongly prefer structural upgrades over prompt bloat:\n\
         1. Forge deterministic executable helpers in `agents/{slug}/bin/<name>` (`chmod +x`, `#!/bin/sh` or `#!/bin/bash`) or situational playbooks in `skills/<name>/SKILL.md` (+ optional `bin/`).\n\
         2. Add or refine VM lifecycle hooks in `agents/{slug}/hooks/` (`pre-command`, `post-command`, `pre-finish`; must be `chmod +x` with a `#!` shebang).\n\
         3. Tune grouped YAML options in `agents/{slug}/AGENT.md` (`model:`, `context:`, `limits:`, `writes:`, `landing:`).\n\
         4. Make minimal, surgical edits to `AGENT.md` instructions — prune or replace redundant lines rather than appending paragraphs.\n\n\
         Verification requirements before finishing:\n\
         - Inspect the friction digest and cited raw session traces before proposing edits.\n\
         - Test every new or modified `bin/` helper and `hooks/*` script directly in Bash against realistic sample inputs from the evidence.\n\
         - Ensure every file in `bin/` and `hooks/` has `chmod +x` and a valid `#!` header.\n\
         - If no meaningful, grounded improvement is justified by the evidence, make no edits and explain why.\n\
         - In your final answer, summarize each change and cite the exact session IDs and friction signals that motivated it.",
        evidence_fallback_dir.display(),
        evidence_fallback_dir.display(),
    )
}

/// Builds the initial user prompt handed to the `ansi learn` session.
#[must_use]
pub fn build_learn_prompt(report: &FrictionReport, target: &LearnTarget) -> String {
    let mut prompt = format!(
        "Analyze the friction digest for target agent `{}` ({} session(s) reviewed, {} friction signal(s)).\n",
        target.slug,
        report.sessions.len(),
        report.items.len()
    );
    if !report.items.is_empty() {
        prompt.push_str("\nTop friction signals:\n");
        for item in report.items.iter().take(15) {
            prompt.push_str(&format!(
                "- [{}] session={} cursor={}: {}\n",
                item.kind.as_str(),
                item.session_id,
                item.cursor,
                item.summary
            ));
        }
    }
    if !report.prior_learn_sessions.is_empty() {
        prompt.push_str(
            "\nPrior `ansi learn` sessions (respect any previous user rejections/steering):\n",
        );
        for prior in report.prior_learn_sessions.iter().take(5) {
            prompt.push_str(&format!(
                "- session={} ({}): {}\n",
                prior.session_id, prior.outcome, prior.summary
            ));
        }
    }
    prompt.push_str(
        "\nInspect the full evidence bundle (`friction.json` and `sessions/*.jsonl`), implement grounded structural upgrades in the staged workspace, test every new script/hook, and summarize your changes with cited sessions.",
    );
    prompt
}
