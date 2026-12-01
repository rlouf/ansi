//! The changeset is the product. It is serializable, content-addressed, and
//! every destructive op records the pre-image kind, hash, and mode it expects
//! to find at commit time. That complete identity makes drift detection and
//! three-way merge possible without erasing concurrent permission changes.

use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::manifest::{Entry, Kind, Manifest};
use crate::paths::validate_rel;

pub const FORMAT_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Op {
    Add {
        path: String,
        kind: Kind,
        hash: String,
        mode: u32,
        size: u64,
    },
    Modify {
        path: String,
        pre_kind: Kind,
        pre_hash: String,
        pre_mode: u32,
        kind: Kind,
        hash: String,
        mode: u32,
    },
    Remove {
        path: String,
        pre_kind: Kind,
        pre_hash: String,
        pre_mode: u32,
    },
    Rename {
        from: String,
        to: String,
        kind: Kind,
        hash: String,
        pre_mode: u32,
        mode: u32,
        size: u64,
    },
    Chmod {
        path: String,
        kind: Kind,
        pre_hash: String,
        pre_mode: u32,
        mode: u32,
    },
}

impl Op {
    /// Paths in the *base* this op will touch (rename touches two).
    pub fn touched(&self) -> Vec<&str> {
        match self {
            Op::Add { path, .. }
            | Op::Modify { path, .. }
            | Op::Remove { path, .. }
            | Op::Chmod { path, .. } => vec![path],
            Op::Rename { from, to, .. } => vec![from, to],
        }
    }
}

/// A read dependency the producer declares: at commit time the base's file
/// at `path` must still hash to `hash` (`None` = must still be absent).
/// This is the cheap road to serializability-for-declared-reads: a plain
/// diff cannot see reads, but an agent runtime knows what it read and can
/// pin those premises. Violations fail the commit under *every* policy —
/// an assert is a correctness claim, not a preference.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assert {
    pub path: String,
    pub hash: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Changeset {
    pub stagefs: u32,
    pub stage_id: String,
    pub ops: Vec<Op>,
    /// Read assertions (see [`Assert`]). Omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asserts: Vec<Assert>,
}

impl Changeset {
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Ingest-time validation: changesets may cross a trust boundary.
    pub fn validate(&self) -> crate::error::Result<()> {
        if self.stagefs != FORMAT_VERSION {
            return Err(crate::error::Error::UnsupportedFormat {
                found: self.stagefs,
                supported: FORMAT_VERSION,
            });
        }
        let mut touched = BTreeSet::new();
        let mut removed = BTreeSet::new();
        for op in &self.ops {
            validate_op(op)?;
            for p in op.touched() {
                validate_rel(p)?;
                if !touched.insert(p) {
                    let replaces_removal = match op {
                        Op::Add { path, .. } if path == p => removed.remove(p),
                        Op::Add { .. }
                        | Op::Modify { .. }
                        | Op::Remove { .. }
                        | Op::Rename { .. }
                        | Op::Chmod { .. } => false,
                    };
                    if !replaces_removal {
                        return Err(crate::error::Error::InvalidChangeset(format!(
                            "path {p:?} is touched more than once"
                        )));
                    }
                }
            }
            if let Op::Remove { path, .. } = op {
                removed.insert(path.as_str());
            }
        }
        validate_path_relationships(touched.iter().copied())?;
        for a in &self.asserts {
            validate_rel(&a.path)?;
            if let Some(hash) = &a.hash {
                validate_hash(hash)?;
            }
        }
        Ok(())
    }

    pub fn summary(&self) -> (usize, usize, usize, usize, usize) {
        let (mut a, mut m, mut d, mut r, mut c) = (0, 0, 0, 0, 0);
        for op in &self.ops {
            match op {
                Op::Add { .. } => a += 1,
                Op::Modify { .. } => m += 1,
                Op::Remove { .. } => d += 1,
                Op::Rename { .. } => r += 1,
                Op::Chmod { .. } => c += 1,
            }
        }
        (a, m, d, r, c)
    }
}

fn validate_op(op: &Op) -> crate::error::Result<()> {
    match op {
        Op::Add {
            kind,
            hash,
            mode,
            size,
            ..
        } => {
            validate_hash(hash)?;
            validate_mode(*mode)?;
            if *kind == Kind::Symlink && *size != 0 {
                return Err(crate::error::Error::InvalidChangeset(
                    "symlink add must have size zero".to_string(),
                ));
            }
        }
        Op::Modify {
            pre_kind,
            pre_hash,
            pre_mode,
            kind,
            hash,
            mode,
            ..
        } => {
            validate_hash(pre_hash)?;
            validate_hash(hash)?;
            validate_mode(*pre_mode)?;
            validate_mode(*mode)?;
            if pre_kind != kind || pre_hash == hash {
                return Err(crate::error::Error::InvalidChangeset(
                    "modify must change content without changing kind".to_string(),
                ));
            }
        }
        Op::Remove {
            pre_hash, pre_mode, ..
        } => {
            validate_hash(pre_hash)?;
            validate_mode(*pre_mode)?;
        }
        Op::Rename {
            kind,
            hash,
            pre_mode,
            mode,
            size,
            ..
        } => {
            validate_hash(hash)?;
            validate_mode(*pre_mode)?;
            validate_mode(*mode)?;
            if *kind == Kind::Symlink && *size != 0 {
                return Err(crate::error::Error::InvalidChangeset(
                    "symlink rename must have size zero".to_string(),
                ));
            }
        }
        Op::Chmod {
            kind,
            pre_hash,
            pre_mode,
            mode,
            ..
        } => {
            validate_hash(pre_hash)?;
            validate_mode(*pre_mode)?;
            validate_mode(*mode)?;
            if *kind != Kind::File || pre_mode == mode {
                return Err(crate::error::Error::InvalidChangeset(
                    "chmod must change a regular file mode".to_string(),
                ));
            }
        }
    }
    Ok(())
}

fn validate_hash(hash: &str) -> crate::error::Result<()> {
    let valid = hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !valid {
        return Err(crate::error::Error::InvalidChangeset(format!(
            "invalid blake3 hash {hash:?}"
        )));
    }
    Ok(())
}

fn validate_mode(mode: u32) -> crate::error::Result<()> {
    if mode > 0o7777 {
        return Err(crate::error::Error::InvalidChangeset(format!(
            "mode {mode:o} is outside the supported permission range"
        )));
    }
    Ok(())
}

pub(crate) fn validate_composition(changesets: &[Changeset]) -> crate::error::Result<()> {
    for changeset in changesets {
        changeset.validate()?;
    }
    validate_path_relationships(
        changesets
            .iter()
            .flat_map(|changeset| changeset.ops.iter())
            .flat_map(Op::touched),
    )
}

fn validate_path_relationships<'a>(
    paths: impl IntoIterator<Item = &'a str>,
) -> crate::error::Result<()> {
    let paths: BTreeSet<&str> = paths.into_iter().collect();
    for path in &paths {
        for (separator, _) in path.match_indices('/') {
            let ancestor = &path[..separator];
            if paths.contains(ancestor) {
                return Err(crate::error::Error::InvalidChangeset(format!(
                    "paths {ancestor:?} and {path:?} have an ancestor relationship"
                )));
            }
        }
    }
    Ok(())
}

/// Diff two manifests into a changeset.
///
/// Rename inference is git's exact-content pass: a removed path and an added
/// path with the same unique hash+kind pair up. Similarity-scored renames
/// (rename+edit) are a v2 item; today they surface as Remove+Add, which is
/// correct, just less pretty.
pub fn compute(stage_id: &str, base: &Manifest, work: &Manifest) -> Changeset {
    let mut ops = Vec::new();
    let mut removed: Vec<(&String, &Entry)> = Vec::new();
    let mut added: Vec<(&String, &Entry)> = Vec::new();

    for (path, b) in base {
        match work.get(path) {
            None => removed.push((path, b)),
            Some(w) => {
                if w.kind != b.kind {
                    // kind flip (file <-> symlink): clearest as remove+add
                    removed.push((path, b));
                    added.push((path, w));
                } else if w.hash != b.hash {
                    ops.push(Op::Modify {
                        path: path.clone(),
                        pre_kind: b.kind,
                        pre_hash: b.hash.clone(),
                        pre_mode: b.mode,
                        kind: w.kind,
                        hash: w.hash.clone(),
                        mode: w.mode,
                    });
                } else if w.mode != b.mode {
                    ops.push(Op::Chmod {
                        path: path.clone(),
                        kind: b.kind,
                        pre_hash: b.hash.clone(),
                        pre_mode: b.mode,
                        mode: w.mode,
                    });
                }
            }
        }
    }
    for (path, w) in work {
        if !base.contains_key(path) {
            added.push((path, w));
        }
    }

    // Unique-hash rename pairing.
    let mut removed_by_hash: HashMap<(&str, Kind), Vec<usize>> = HashMap::new();
    for (i, (_, e)) in removed.iter().enumerate() {
        removed_by_hash
            .entry((e.hash.as_str(), e.kind))
            .or_default()
            .push(i);
    }
    let mut added_by_hash: HashMap<(&str, Kind), Vec<usize>> = HashMap::new();
    for (i, (_, e)) in added.iter().enumerate() {
        added_by_hash
            .entry((e.hash.as_str(), e.kind))
            .or_default()
            .push(i);
    }
    let mut removed_used = vec![false; removed.len()];
    let mut added_used = vec![false; added.len()];
    for (key, rs) in &removed_by_hash {
        if rs.len() == 1 {
            if let Some(as_) = added_by_hash.get(key) {
                if as_.len() == 1 {
                    let (ri, ai) = (rs[0], as_[0]);
                    removed_used[ri] = true;
                    added_used[ai] = true;
                    let (from, e) = removed[ri];
                    let (to, target) = added[ai];
                    ops.push(Op::Rename {
                        from: from.clone(),
                        to: to.clone(),
                        kind: e.kind,
                        hash: e.hash.clone(),
                        pre_mode: e.mode,
                        mode: target.mode,
                        size: target.size,
                    });
                }
            }
        }
    }
    for (i, (path, e)) in removed.iter().enumerate() {
        if !removed_used[i] {
            ops.push(Op::Remove {
                path: (*path).clone(),
                pre_kind: e.kind,
                pre_hash: e.hash.clone(),
                pre_mode: e.mode,
            });
        }
    }
    for (i, (path, e)) in added.iter().enumerate() {
        if !added_used[i] {
            ops.push(Op::Add {
                path: (*path).clone(),
                kind: e.kind,
                hash: e.hash.clone(),
                mode: e.mode,
                size: e.size,
            });
        }
    }

    ops.sort_by(|a, b| a.touched()[0].cmp(b.touched()[0]));
    Changeset {
        stagefs: FORMAT_VERSION,
        stage_id: stage_id.to_string(),
        ops,
        asserts: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Entry, Kind};

    fn e(hash: &str, mode: u32) -> Entry {
        Entry {
            kind: Kind::File,
            hash: hash.into(),
            size: 1,
            mode,
            mtime: (0, 0),
        }
    }

    fn h(digit: char) -> String {
        digit.to_string().repeat(64)
    }

    #[test]
    fn detects_rename_modify_chmod() {
        let mut base = Manifest::new();
        base.insert("a.txt".into(), e("h1", 0o644));
        base.insert("b.txt".into(), e("h2", 0o644));
        base.insert("c.txt".into(), e("h3", 0o644));
        let mut work = Manifest::new();
        work.insert("a2.txt".into(), e("h1", 0o644)); // rename
        work.insert("b.txt".into(), e("h2x", 0o644)); // modify
        work.insert("c.txt".into(), e("h3", 0o755)); // chmod
        work.insert("d.txt".into(), e("h4", 0o644)); // add

        let cs = compute("s", &base, &work);
        let (a, m, d, r, c) = cs.summary();
        assert_eq!((a, m, d, r, c), (1, 1, 0, 1, 1));
        assert!(cs.ops.iter().any(|o| matches!(o,
            Op::Rename { from, to, .. } if from == "a.txt" && to == "a2.txt")));
    }

    #[test]
    fn ambiguous_hashes_do_not_rename() {
        let mut base = Manifest::new();
        base.insert("a".into(), e("same", 0o644));
        base.insert("b".into(), e("same", 0o644));
        let mut work = Manifest::new();
        work.insert("c".into(), e("same", 0o644));
        let cs = compute("s", &base, &work);
        let (a, _, d, r, _) = cs.summary();
        assert_eq!((a, d, r), (1, 2, 0));
    }

    #[test]
    fn validation_rejects_output_beneath_symlink() {
        let cs = Changeset {
            stagefs: FORMAT_VERSION,
            stage_id: "000000000000".into(),
            ops: vec![
                Op::Add {
                    path: "escape".into(),
                    kind: Kind::Symlink,
                    hash: h('a'),
                    mode: 0o777,
                    size: 0,
                },
                Op::Add {
                    path: "escape/pwned".into(),
                    kind: Kind::File,
                    hash: h('b'),
                    mode: 0o644,
                    size: 0,
                },
            ],
            asserts: Vec::new(),
        };

        assert!(cs.validate().is_err());
    }

    #[test]
    fn validation_rejects_duplicate_touched_paths() {
        let cs = Changeset {
            stagefs: FORMAT_VERSION,
            stage_id: "000000000000".into(),
            ops: vec![
                Op::Add {
                    path: "same".into(),
                    kind: Kind::File,
                    hash: h('a'),
                    mode: 0o644,
                    size: 0,
                },
                Op::Remove {
                    path: "same".into(),
                    pre_kind: Kind::File,
                    pre_hash: h('b'),
                    pre_mode: 0o644,
                },
            ],
            asserts: Vec::new(),
        };

        assert!(cs.validate().is_err());
    }

    #[test]
    fn validation_allows_remove_then_add_kind_flip() {
        let cs = Changeset {
            stagefs: FORMAT_VERSION,
            stage_id: "000000000000".into(),
            ops: vec![
                Op::Remove {
                    path: "same".into(),
                    pre_kind: Kind::File,
                    pre_hash: h('a'),
                    pre_mode: 0o644,
                },
                Op::Add {
                    path: "same".into(),
                    kind: Kind::Symlink,
                    hash: h('b'),
                    mode: 0o777,
                    size: 0,
                },
            ],
            asserts: Vec::new(),
        };

        assert!(cs.validate().is_ok());
    }

    #[test]
    fn validation_rejects_ancestor_descendant_operations() {
        let cases = [
            vec![
                Op::Remove {
                    path: "node".into(),
                    pre_kind: Kind::File,
                    pre_hash: h('a'),
                    pre_mode: 0o644,
                },
                Op::Add {
                    path: "node/child".into(),
                    kind: Kind::File,
                    hash: h('b'),
                    mode: 0o644,
                    size: 0,
                },
            ],
            vec![Op::Rename {
                from: "node".into(),
                to: "node/child".into(),
                kind: Kind::File,
                hash: h('a'),
                pre_mode: 0o644,
                mode: 0o644,
                size: 1,
            }],
            vec![
                Op::Chmod {
                    path: "node".into(),
                    kind: Kind::File,
                    pre_hash: h('a'),
                    pre_mode: 0o644,
                    mode: 0o755,
                },
                Op::Add {
                    path: "node/child".into(),
                    kind: Kind::File,
                    hash: h('b'),
                    mode: 0o644,
                    size: 0,
                },
            ],
        ];

        for ops in cases {
            let cs = Changeset {
                stagefs: FORMAT_VERSION,
                stage_id: "000000000000".into(),
                ops,
                asserts: Vec::new(),
            };
            assert!(cs.validate().is_err());
        }
    }

    #[test]
    fn validation_rejects_reserved_state_paths() {
        let cs = Changeset {
            stagefs: FORMAT_VERSION,
            stage_id: "000000000000".into(),
            ops: vec![Op::Remove {
                path: ".stagefs/locks/global".into(),
                pre_kind: Kind::File,
                pre_hash: h('a'),
                pre_mode: 0o644,
            }],
            asserts: Vec::new(),
        };

        assert!(cs.validate().is_err());
    }

    #[test]
    fn validation_rejects_unsupported_format() {
        let cs = Changeset {
            stagefs: FORMAT_VERSION + 1,
            stage_id: "000000000000".into(),
            ops: Vec::new(),
            asserts: Vec::new(),
        };

        assert!(cs.validate().is_err());
    }

    #[test]
    fn validation_rejects_invalid_hashes_and_modes() {
        let invalid_hash = Changeset {
            stagefs: FORMAT_VERSION,
            stage_id: "000000000000".into(),
            ops: vec![Op::Add {
                path: "file".into(),
                kind: Kind::File,
                hash: "not-a-blake3-hash".into(),
                mode: 0o644,
                size: 1,
            }],
            asserts: Vec::new(),
        };
        let invalid_mode = Changeset {
            stagefs: FORMAT_VERSION,
            stage_id: "000000000000".into(),
            ops: vec![Op::Add {
                path: "file".into(),
                kind: Kind::File,
                hash: "a".repeat(64),
                mode: 0o10000,
                size: 1,
            }],
            asserts: Vec::new(),
        };

        assert!(invalid_hash.validate().is_err());
        assert!(invalid_mode.validate().is_err());
    }

    #[test]
    fn validation_rejects_invalid_operation_invariants() {
        let cases = [
            Op::Modify {
                path: "file".into(),
                pre_kind: Kind::Symlink,
                pre_hash: h('a'),
                pre_mode: 0o777,
                kind: Kind::File,
                hash: h('b'),
                mode: 0o644,
            },
            Op::Modify {
                path: "file".into(),
                pre_kind: Kind::File,
                pre_hash: h('a'),
                pre_mode: 0o644,
                kind: Kind::File,
                hash: h('a'),
                mode: 0o755,
            },
            Op::Chmod {
                path: "link".into(),
                kind: Kind::Symlink,
                pre_hash: h('a'),
                pre_mode: 0o777,
                mode: 0o755,
            },
            Op::Chmod {
                path: "file".into(),
                kind: Kind::File,
                pre_hash: h('a'),
                pre_mode: 0o644,
                mode: 0o644,
            },
        ];

        for op in cases {
            let changeset = Changeset {
                stagefs: FORMAT_VERSION,
                stage_id: "000000000000".into(),
                ops: vec![op],
                asserts: Vec::new(),
            };
            assert!(changeset.validate().is_err());
        }
    }
}
