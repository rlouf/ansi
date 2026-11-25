//! Self-contained changeset packs — the multi-node hinge.
//!
//! A pack is a plain directory:
//!
//! ```text
//! pack/
//!   changeset.json    the wire-format changeset, asserts included
//!   blobs/<blake3>    required payloads: post-images for
//!                     add/modify/rename and pre-images (ancestors)
//!                     for modify
//! ```
//!
//! Because ancestors ride along, a receiver runs the same plan →
//! merge → WAL engine against its own live base with zero access to
//! the sender's trees. Content addressing is location-free, so a
//! commit becomes a message.
//!
//! Packs cross a trust boundary. Load verifies every blob against its
//! own name and every path against the traversal rules, once, before
//! any planning. Planning freezes and verifies file blobs again so
//! later pack-directory mutation cannot change an action's bytes.
//!
//! Note what is gone from the old apply path: the full-base walk and
//! the synthesized scratch trees. `PackSrc` feeds the planner
//! directly. Blob files freeze into plan-owned storage with a reflink,
//! tying verification to the bytes that apply will use. A pack that
//! touches one file in a 100 GB base still probes one file.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::changeset::{Changeset, Op, FORMAT_VERSION};
use crate::commit::{OnConflict, SourceChange, Sources};
use crate::error::{Error, IoCtx, Result};
use crate::manifest::{hash_bytes, Kind};
use crate::stage::Stage;
use crate::train::{train, MemberSpec};
use crate::CommitReport;

fn blob_path(pack: &Path, hash: &str) -> PathBuf {
    pack.join("blobs").join(hash)
}

fn write_blob(pack: &Path, hash: &str, bytes: &[u8]) -> Result<()> {
    let p = blob_path(pack, hash);
    if p.exists() {
        return Ok(()); // content-addressed: same hash, same bytes
    }
    fs::write(&p, bytes).ctx(&p)
}

fn read_blob(pack: &Path, hash: &str) -> Result<Vec<u8>> {
    let p = blob_path(pack, hash);
    let bytes =
        fs::read(p).map_err(|error| Error::Pack(format!("cannot read blob {hash}: {error}")))?;
    if hash_bytes(&bytes) != hash {
        return Err(Error::Pack(format!("blob {hash} fails its own hash")));
    }
    Ok(bytes)
}

/// Bytes of `rel` as the manifest hashes them: file content, or the
/// symlink target string.
fn read_side(root: &Path, rel: &str, kind: Kind) -> Result<Vec<u8>> {
    let p = crate::paths::join(root, rel)?;
    match kind {
        Kind::File => fs::read(&p).ctx(&p),
        Kind::Symlink => Ok(fs::read_link(&p)
            .ctx(&p)?
            .to_string_lossy()
            .into_owned()
            .into_bytes()),
    }
}

impl Stage {
    /// Export this stage's changeset and required payload blobs into `dest`.
    ///
    /// Quiesce the work tree and use a fresh destination while exporting.
    /// The result is self-contained: ship it, then land it elsewhere with
    /// [`crate::apply_pack`] or a train. Pack loading rejects inconsistent
    /// blobs before planning.
    pub fn export_pack(&self, dest: impl AsRef<Path>) -> Result<Changeset> {
        let dest = dest.as_ref();
        let cs = self.changeset()?;
        fs::create_dir_all(dest.join("blobs")).ctx(dest)?;
        let (work, orig) = (self.path(), self.orig());
        for op in &cs.ops {
            match op {
                Op::Add {
                    path, kind, hash, ..
                } => {
                    write_blob(dest, hash, &read_side(&work, path, *kind)?)?;
                }
                Op::Rename { to, kind, hash, .. } => {
                    write_blob(dest, hash, &read_side(&work, to, *kind)?)?;
                }
                Op::Modify {
                    path,
                    pre_kind,
                    pre_hash,
                    kind,
                    hash,
                    ..
                } => {
                    write_blob(dest, hash, &read_side(&work, path, *kind)?)?;
                    write_blob(dest, pre_hash, &read_side(&orig, path, *pre_kind)?)?;
                }
                Op::Remove { .. } | Op::Chmod { .. } => {}
            }
        }
        let bytes = serde_json::to_vec_pretty(&cs)?;
        fs::write(dest.join("changeset.json"), bytes).ctx(dest)?;
        Ok(cs)
    }
}

/// A verified pack, ready to feed the planner.
pub(crate) struct PackSrc {
    dir: PathBuf,
    /// rel -> (post-image hash, kind) for add/modify/rename targets.
    post: BTreeMap<String, (String, Kind, Option<u64>)>,
    /// rel -> (pre-image hash, kind) for modify ancestors.
    pre: BTreeMap<String, (String, Kind)>,
}

impl PackSrc {
    pub(crate) fn load(dir: &Path) -> Result<(Changeset, PackSrc)> {
        let cs_path = dir.join("changeset.json");
        let bytes = fs::read(&cs_path).ctx(&cs_path)?;
        #[derive(Deserialize)]
        struct FormatHeader {
            stagefs: u32,
        }
        let header: FormatHeader = serde_json::from_slice(&bytes)?;
        if header.stagefs != FORMAT_VERSION {
            return Err(Error::UnsupportedFormat {
                found: header.stagefs,
                supported: FORMAT_VERSION,
            });
        }
        let cs: Changeset = serde_json::from_slice(&bytes)?;
        cs.validate()?; // paths cross a trust boundary
        let mut post = BTreeMap::new();
        let mut pre = BTreeMap::new();
        for op in &cs.ops {
            match op {
                Op::Add {
                    path,
                    kind,
                    hash,
                    size,
                    ..
                } => {
                    post.insert(path.clone(), (hash.clone(), *kind, Some(*size)));
                }
                Op::Rename {
                    to,
                    kind,
                    hash,
                    size,
                    ..
                } => {
                    post.insert(to.clone(), (hash.clone(), *kind, Some(*size)));
                }
                Op::Modify {
                    path,
                    pre_kind,
                    pre_hash,
                    kind,
                    hash,
                    ..
                } => {
                    post.insert(path.clone(), (hash.clone(), *kind, None));
                    pre.insert(path.clone(), (pre_hash.clone(), *pre_kind));
                }
                Op::Remove { .. } | Op::Chmod { .. } => {}
            }
        }
        // Verify every required blob before planning. A pack with a bad
        // blob must fail loudly here, not halfway through an apply.
        for (hash, kind, expected_size) in post.values() {
            let bytes = read_blob(dir, hash)?;
            if *kind == Kind::File && expected_size.is_some_and(|size| size != bytes.len() as u64) {
                return Err(Error::Pack(format!(
                    "blob {hash} does not match its declared size"
                )));
            }
        }
        for (hash, _) in pre.values() {
            read_blob(dir, hash)?;
        }
        Ok((
            cs,
            PackSrc {
                dir: dir.to_path_buf(),
                post,
                pre,
            },
        ))
    }

    fn missing(rel: &str) -> Error {
        Error::Pack(format!("pack references no blob for path {rel}"))
    }
}

impl Sources for PackSrc {
    fn ours_bytes(&self, rel: &str, _kind: Kind) -> Result<Option<Vec<u8>>> {
        let (hash, _, _) = self.post.get(rel).ok_or_else(|| PackSrc::missing(rel))?;
        read_blob(&self.dir, hash).map(Some)
    }
    fn ours_file(&self, rel: &str) -> Option<PathBuf> {
        // The blob file IS the content. Clean applies reflink from
        // the blob store; no bytes are rewritten.
        match self.post.get(rel) {
            Some((hash, Kind::File, _)) => Some(blob_path(&self.dir, hash)),
            _ => None,
        }
    }
    fn ancestor_bytes(&self, rel: &str, _kind: Kind) -> Result<Option<Vec<u8>>> {
        let (hash, _) = self.pre.get(rel).ok_or_else(|| PackSrc::missing(rel))?;
        read_blob(&self.dir, hash).map(Some)
    }
    fn source_change(&self, rel: &str) -> SourceChange {
        SourceChange::Reject(Error::Pack(format!(
            "blob for path {rel} changed after verification"
        )))
    }
}

/// Land a pack on `base`: a train of one.
pub fn apply_pack(
    base: impl AsRef<Path>,
    pack: impl AsRef<Path>,
    policy: OnConflict,
) -> Result<CommitReport> {
    let landed = train(
        base,
        &[MemberSpec::Pack(pack.as_ref().to_path_buf())],
        policy,
    )?;
    Ok(landed.report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changeset::FORMAT_VERSION;
    use crate::commit::{self, BaseState, BaseView, PlanInput, Planned};

    #[test]
    fn pack_blob_changed_after_load_is_rejected_during_planning() {
        let root = tempfile::tempdir().unwrap();
        let pack = root.path().join("pack");
        let base = root.path().join("base");
        fs::create_dir_all(pack.join("blobs")).unwrap();
        fs::create_dir(&base).unwrap();
        let hash = hash_bytes(b"AAAA");
        let changeset = Changeset {
            stagefs: FORMAT_VERSION,
            stage_id: "000000000000".into(),
            ops: vec![Op::Add {
                path: "landed".into(),
                kind: Kind::File,
                hash: hash.clone(),
                mode: 0o644,
                size: 4,
            }],
            asserts: Vec::new(),
        };
        fs::write(
            pack.join("changeset.json"),
            serde_json::to_vec(&changeset).unwrap(),
        )
        .unwrap();
        fs::write(blob_path(&pack, &hash), "AAAA").unwrap();
        let (changeset, source) = PackSrc::load(&pack).unwrap();
        fs::write(blob_path(&pack, &hash), "BBBB").unwrap();
        let input = PlanInput {
            cs: &changeset,
            src: &source,
        };
        let mut view = BaseView::new();
        view.insert("landed".into(), BaseState::Absent);

        let result = commit::plan_for(&[input], &view, &base, root.path(), OnConflict::Fail);

        match result {
            Err(Error::Pack(_)) => {}
            Err(error) => panic!("expected pack error, got {error:?}"),
            Ok(Planned::Ready(_)) => panic!("changed pack source was accepted"),
            Ok(Planned::BaseMoved(path)) => {
                panic!("pack source was treated as base movement: {path}")
            }
            Ok(Planned::SourceMoved { path, .. }) => {
                panic!("pack source was treated as retryable movement: {path}")
            }
        }
    }

    #[test]
    fn prepared_pack_source_is_immutable() {
        let root = tempfile::tempdir().unwrap();
        let pack = root.path().join("pack");
        let base = root.path().join("base");
        fs::create_dir_all(pack.join("blobs")).unwrap();
        fs::create_dir(&base).unwrap();
        let hash = hash_bytes(b"AAAA");
        let changeset = Changeset {
            stagefs: FORMAT_VERSION,
            stage_id: "000000000000".into(),
            ops: vec![Op::Add {
                path: "landed".into(),
                kind: Kind::File,
                hash: hash.clone(),
                mode: 0o644,
                size: 4,
            }],
            asserts: Vec::new(),
        };
        fs::write(
            pack.join("changeset.json"),
            serde_json::to_vec(&changeset).unwrap(),
        )
        .unwrap();
        fs::write(blob_path(&pack, &hash), "AAAA").unwrap();
        let (changeset, source) = PackSrc::load(&pack).unwrap();
        let input = PlanInput {
            cs: &changeset,
            src: &source,
        };
        let mut view = BaseView::new();
        view.insert("landed".into(), BaseState::Absent);
        let prepared = match commit::plan_for(&[input], &view, &base, root.path(), OnConflict::Fail)
            .unwrap()
        {
            Planned::Ready(prepared) => prepared,
            Planned::BaseMoved(path) => panic!("base moved unexpectedly: {path}"),
            Planned::SourceMoved { path, .. } => panic!("source moved unexpectedly: {path}"),
        };
        fs::write(blob_path(&pack, &hash), "BBBB").unwrap();

        commit::apply_unlogged(&base, &prepared.actions).unwrap();

        assert_eq!(fs::read(base.join("landed")).unwrap(), b"AAAA");
    }
}
